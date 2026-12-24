//! Loopback link to the OpenLink server process.
//!
//! Tracking is pushed to SteamVR **from this thread the moment a packet arrives**, rather than
//! being buffered until the next `RunFrame`, so a pose never waits on vrserver's main loop.

use crate::devices::{self, to_ovr_pose, to_ovr_pose_from};
use crate::host::host;
use crate::presence::Presence;
use crate::ovr::{k_unTrackedDeviceIndexInvalid, prop, DriverPose_t};
use crate::state::{display_cache, shared, DisplayConfig};
use openlink_protocol::{self as proto, time::monotonic_ns, DriverSettings, FromDriver, Hand, PredictionMode, ToDriver};
use openlink_tracking::{
    controller_raw_from_grip, straight_point, to_driver_pose, ControllerModel, PreciseSwingPredictor, SwingPredictor,
    PRECISE_PHOTON_SHARE,
};
use openlink_protocol::net::CloneSocket;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// If no tracking arrives for this long the devices are reported disconnected.
const TRACKING_TIMEOUT: Duration = Duration::from_millis(500);
const HEARTBEAT_EVERY: Duration = Duration::from_millis(500);

pub struct Link {
    socket: UdpSocket,
    server: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Link {
    pub fn start() -> std::io::Result<Self> {
        let socket = openlink_protocol::net::bind_udp((Ipv4Addr::LOCALHOST, proto::DRIVER_PORT))?;
        socket.set_read_timeout(Some(Duration::from_millis(50)))?;
        let server = SocketAddr::from((Ipv4Addr::LOCALHOST, proto::SERVER_DRIVER_PORT));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let socket = socket.clone_socket()?;
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("openlink-link".into())
                .spawn(move || run(socket, server, stop))?
        };
        Ok(Self {
            socket,
            server,
            stop,
            thread: Some(thread),
        })
    }

    pub fn send(&self, msg: &FromDriver) {
        let _ = self.socket.send_to(&proto::encode(msg), self.server);
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One controller's predictors: the one of the prediction mode in use, and the other at rest.
#[derive(Default)]
struct Swing {
    link: SwingPredictor,
    precise: PreciseSwingPredictor,
}

impl Swing {
    fn reset(&mut self) {
        self.link.reset();
        self.precise.reset();
    }
}

fn run(socket: UdpSocket, server: SocketAddr, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; 2048];
    let mut last_tracking: Option<Instant> = None;
    let mut presence: [Presence; 2] = Default::default();
    let mut swings: [Swing; 2] = Default::default();
    let mut settings = DriverSettings::default();
    let mut last_heartbeat = Instant::now() - HEARTBEAT_EVERY;
    #[cfg(any(target_os = "linux", windows))]
    let mut stats = crate::stats::Sampler::default();

    while !stop.load(Ordering::Acquire) {
        if last_heartbeat.elapsed() >= HEARTBEAT_EVERY {
            let _ = socket.send_to(&proto::encode(&FromDriver::Heartbeat), server);
            last_heartbeat = Instant::now();
        }
        #[cfg(any(target_os = "linux", windows))]
        if let Some(s) = stats.poll() {
            let _ = socket.send_to(&proto::encode(&FromDriver::Stats(s)), server);
        }

        match socket.recv_from(&mut buf) {
            Ok((n, from)) if from.ip().is_loopback() => {
                match proto::decode::<ToDriver>(&buf[..n]) {
                    Ok(msg) => handle(msg, &mut last_tracking, &mut presence, &mut swings, &mut settings),
                    Err(e) => log::warn!("bad datagram from server: {e}"),
                }
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => {
                log::error!("link socket: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        if last_tracking.is_some_and(|t| t.elapsed() > TRACKING_TIMEOUT) {
            log::info!("tracking timed out; marking devices disconnected");
            last_tracking = None;
            shared().tracking_active.store(false, Ordering::Release);
            presence.iter_mut().for_each(Presence::reset);
            swings.iter_mut().for_each(Swing::reset);
            report_disconnected();
        }
    }
}

/// What SteamVR is told of the head's velocity (see the head in `handle`).
const HMD_VELOCITY_SCALE: f64 = 0.01;

fn handle(
    msg: ToDriver,
    last_tracking: &mut Option<Instant>,
    presence: &mut [Presence; 2],
    swings: &mut [Swing; 2],
    settings: &mut DriverSettings,
) {
    let s = shared();
    match msg {
        ToDriver::HeadsetConnected(info) => {
            log::info!(
                "headset connected: {} ({}x{} @ {} Hz)",
                info.model,
                info.eye_width,
                info.eye_height,
                info.current_refresh_rate
            );
            let d = DisplayConfig::from_headset(&info);
            if display_cache::load().as_ref() != Some(&info) {
                if let Err(e) = display_cache::save(&info) {
                    log::error!("cannot save the headset's display for the next SteamVR start: {e}");
                }
            }
            // SteamVR keeps the display it started with (see `DisplayConfig::renders_like`), so
            // a different headset needs a restart, which picks the saved display up. Only ask
            // once the cache holds it, or the restarted SteamVR would ask again, forever.
            if !s.startup_display.renders_like(&d)
                && display_cache::load().as_ref() == Some(&info)
                && !s.restart_requested.swap(true, Ordering::AcqRel)
            {
                let was = &s.startup_display;
                log::warn!(
                    "SteamVR started for a {}x{} display, the headset wants {}x{} \
                     (FOV {:?}, was {:?}): restarting SteamVR to apply it",
                    was.eye_width,
                    was.eye_height,
                    d.eye_width,
                    d.eye_height,
                    d.fov,
                    was.fov
                );
                host().request_restart("OpenLink: restarting SteamVR for the headset's display");
            }
            devices::apply_display(&d);
            let (rate, old_rate) = (d.refresh_rate, std::mem::replace(&mut *s.display.lock().unwrap(), d).refresh_rate);
            if (rate - old_rate).abs() >= 0.5 {
                log::info!("display now {rate} Hz (was {old_rate} Hz)");
                // The measured period is the old rate's: pace to the nominal one until the
                // headset measures the new one.
                s.vsync_period_ns.store(0, Ordering::Release);
            }
            // After the display is updated, so the settings event this causes finds the rate
            // already applied (see `preferred_refresh_rate_changed`).
            devices::set_preferred_refresh_rate(rate);
            // The controllers the headset ships with, until it says which it has.
            let model = ControllerModel::from_headset_model(&info.model);
            devices::apply_controller_model(Hand::Left, model);
            devices::apply_controller_model(Hand::Right, model);
        }
        ToDriver::HeadsetDisconnected => {
            *last_tracking = None;
            presence.iter_mut().for_each(Presence::reset);
            swings.iter_mut().for_each(Swing::reset);
            s.tracking_active.store(false, Ordering::Release);
            report_disconnected();
        }
        ToDriver::Tracking(sample) => {
            *last_tracking = Some(Instant::now());
            s.tracking_active.store(true, Ordering::Release);
            let h = host();
            let now = monotonic_ns();
            let model = *s.controller_model.lock().unwrap();

            let hmd_id = s.hmd_id.load(Ordering::Acquire);
            // An invalid head sample carries no pose (identity, at the floor): SteamVR has been
            // seen rendering an eye from it anyway. Keep the last good head pose instead.
            if hmd_id != k_unTrackedDeviceIndexInvalid && sample.hmd.flags.is_valid() {
                // The head's velocity is reported scaled right down, so SteamVR practically does
                // not extrapolate it: SteamVR samples the head pose more than once per frame,
                // and with real velocities each new sample re-predicts and the two drift apart
                // frame to frame, which the headset sees as world jitter. The headset predicts the head
                // itself and its reprojection corrects the rest.
                // Not zero: with zero velocity and a fast-moving pose SteamVR kept putting the
                // headset into standby (frames dropped to 0, then black) mid-game.
                let mut st = to_driver_pose(&sample.hmd, None, sample.sample_time_ns, now, &s.prediction);
                st.velocity *= HMD_VELOCITY_SCALE;
                st.angular_velocity *= HMD_VELOCITY_SCALE;
                h.pose_updated(hmd_id, &to_ovr_pose(&st));
            }

            for hand in [Hand::Left, Hand::Right] {
                let slot = &s.controllers[hand as usize];
                let id = slot.id.load(Ordering::Acquire);
                if id == k_unTrackedDeviceIndexInvalid {
                    continue;
                }
                let handles = *slot.handles.lock().unwrap();
                let presence = &mut presence[hand as usize];
                let swing = &mut swings[hand as usize];
                match &sample.controllers[hand as usize] {
                    Some(c) if c.motion.flags.is_valid() => {
                        let off = controller_raw_from_grip(model[hand as usize], hand);
                        let st = to_driver_pose(
                            &c.motion,
                            Some(off),
                            sample.sample_time_ns,
                            now,
                            &s.prediction,
                        );
                        presence.seen(&st, &c.input, Instant::now());
                        let photons_s = s.photon_latency_us.load(Ordering::Acquire) as f64 * 1e-6;
                        match settings.prediction {
                            // SteamVR carries the motion on for as long as the game asks. Calling
                            // the sample older makes that as long as Link does, and giving the
                            // pose at Link's point of the controller makes the same point go
                            // straight (see `SwingPredictor`).
                            PredictionMode::OculusLink => {
                                let predicted =
                                    swing.link.predict(&st, sample.sample_time_ns, s.frame_period_s(), photons_s);
                                let point = straight_point(model[hand as usize], hand);
                                h.pose_updated(id, &to_ovr_pose_from(&predicted, point));
                            }
                            // Exactly what the first 0.2.0 did. SteamVR carries the pose about a
                            // frame and a half, which is what the velocities are made for.
                            PredictionMode::Precise => {
                                let rate = s.display.lock().unwrap().refresh_rate;
                                let steamvr_s = 1.5 / f64::from(rate.clamp(30.0, 240.0));
                                let horizon_s = PRECISE_PHOTON_SHARE * photons_s;
                                let predicted =
                                    swing.precise.predict(&st, sample.sample_time_ns, horizon_s, steamvr_s);
                                h.pose_updated(id, &to_ovr_pose(&predicted));
                            }
                        }
                        if let Some(handles) = &handles {
                            devices::update_inputs(handles, &c.input, st.time_offset_s);
                        }
                    }
                    // Not reported (put down: the Quest drops a resting controller within about
                    // a second) or not locatable: keep it where it was last seen, so SteamVR
                    // shows it resting, then in standby, instead of "not detected".
                    c => {
                        swing.reset();
                        match presence.held() {
                            Some(held) => h.pose_updated(id, &to_ovr_pose(&held)),
                            None => h.pose_updated(id, &DriverPose_t::disconnected()),
                        }
                        if let Some(handles) = &handles {
                            devices::update_inputs(handles, &c.map(|c| c.input).unwrap_or_default(), 0.0);
                        }
                    }
                }
                if let Some(handles) = &handles {
                    h.update_bool(handles.proximity, presence.in_use(Instant::now()), 0.0);
                }
            }
        }
        ToDriver::Controllers(models) => {
            for (hand, model) in [Hand::Left, Hand::Right].into_iter().zip(models) {
                if let Some(model) = model {
                    devices::apply_controller_model(hand, model);
                }
            }
        }
        ToDriver::PhotonLatency { seconds } => devices::set_photon_latency(seconds),
        ToDriver::VsyncShift { shift_ns } => {
            #[cfg(any(target_os = "linux", windows))]
            crate::direct_mode::VSYNC_SHIFT_NS.fetch_add(shift_ns.clamp(-5_000_000, 5_000_000), Ordering::AcqRel);
            #[cfg(not(any(target_os = "linux", windows)))]
            let _ = shift_ns;
        }
        ToDriver::DisplayPeriod { period_ns } => {
            if (5_000_000..40_000_000).contains(&period_ns) {
                let old = s.vsync_period_ns.swap(period_ns, Ordering::AcqRel);
                if (old - period_ns).abs() > 1000 {
                    log::info!("pacing vsync to the headset display: {:.4} Hz", 1e9 / period_ns as f64);
                }
            }
        }
        ToDriver::Settings(new) => {
            // Repeated twice a second: nothing below runs unless something changed.
            if new.prediction != settings.prediction {
                log::info!("controller prediction: {:?}", new.prediction);
                swings.iter_mut().for_each(Swing::reset);
            }
            if new.motion_smoothing != settings.motion_smoothing {
                log::info!("motion smoothing turned {} in the desktop app", if new.motion_smoothing { "on" } else { "off" });
                #[cfg(any(target_os = "linux", windows))]
                crate::direct_mode::allow_smoothing(new.motion_smoothing);
                if new.motion_smoothing {
                    devices::enable_motion_smoothing();
                }
            }
            *settings = new;
        }
        ToDriver::PlayArea(area) => crate::chaperone::update(area),
        ToDriver::Battery(b) => {
            let ids = [
                s.hmd_id.load(Ordering::Acquire),
                s.controllers[0].id.load(Ordering::Acquire),
                s.controllers[1].id.load(Ordering::Acquire),
            ];
            let h = host();
            for (id, state) in ids.into_iter().zip([b.hmd, b.controllers[0], b.controllers[1]]) {
                if id == k_unTrackedDeviceIndexInvalid {
                    continue;
                }
                let c = h.container(id);
                // A device without a reading says so, rather than showing an empty battery.
                h.set_bool(c, prop::DeviceProvidesBatteryStatus_Bool, state.is_some());
                if let Some(state) = state {
                    // OpenVR's "percentage" is 0..1, like ours.
                    h.set_f32(c, prop::DeviceBatteryPercentage_Float, state.level.clamp(0.0, 1.0));
                    h.set_bool(c, prop::DeviceIsCharging_Bool, state.charging);
                }
            }
        }
    }
}

fn report_disconnected() {
    let s = shared();
    let h = host();
    let ids = [
        s.hmd_id.load(Ordering::Acquire),
        s.controllers[0].id.load(Ordering::Acquire),
        s.controllers[1].id.load(Ordering::Acquire),
    ];
    for id in ids
        .into_iter()
        .filter(|&id| id != k_unTrackedDeviceIndexInvalid)
    {
        h.pose_updated(id, &DriverPose_t::disconnected());
    }
}


