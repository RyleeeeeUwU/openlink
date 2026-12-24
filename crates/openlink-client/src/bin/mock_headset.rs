//! A fake Quest for testing the PC side (server + SteamVR driver) without a headset.
//!
//! ```text
//! mock-headset [SERVER_ADDR] [--rate HZ] [--delay-ms MS] [--spin-tilted] [--video-out PATH] [--video-loss PERCENT]
//!              [--give-up SECONDS]
//! ```
//!
//! * default: head gently sways, both controllers do fast Beat Saber style vertical swings
//!   (peak ~11 rad/s) with exact analytic velocities, triggers pulse.
//! * `--delay-ms N`: report every sample as N ms old. If SteamVR's prediction is fed correctly
//!   the controllers in the SteamVR view stay smooth and in phase regardless of N; any error in
//!   our velocities or time offsets shows up as lag or overshoot that grows with N.
//! * `--spin-tilted`: controllers spin at a constant rate about an axis tilted away from every
//!   world and body axis. Used to settle whether `DriverPose_t::vecAngularVelocity` is in
//!   world or local space: with the wrong space, the spin wobbles instead of staying on-axis.
//! * `--yaw-deg A --yaw-hz F`: head yaw oscillation (default 8.6 deg at 0.2 Hz); with
//!   `--yaw-steps` the head jumps between -A and +A instead, holding still in between.
//! * `--still-controllers`: controllers hold still, as world-fixed reference points.
//! * `--video-out PATH`: write the received video stream (Annex B) to PATH. Either way, video
//!   statistics and the frames' render poses are logged every few seconds.
//! * `--poses-out PATH`: write each received frame's render pose to PATH, one line per frame
//!   (present time ns, position xyz, orientation xyzw), to line up with the frames of `--video-out`.
//! * Game audio is played out in real time (into nothing) and its level and jitter buffer
//!   statistics are logged every few seconds. `--audio-out PATH` also writes it to PATH as raw
//!   s16le stereo 48 kHz (`ffplay -f s16le -ar 48000 -ch_layout stereo PATH`).
//! * `--mic-tone`: send a 440 Hz tone as the microphone (silence otherwise).
//! * `--give-up SECONDS`: end once the server was silent this long, as the Quest app goes back to
//!   its status screen.
//! * `--usb`: connect through the server's USB tunnel (TCP on SERVER_ADDR's host, the port the
//!   Quest reaches through `adb reverse`) instead of UDP; the server must be in USB cable mode
//!   with the ADB fallback on.
//! * `--usb-network IFINDEX`: find the server as on a USB network link (NCM): `Hello` to IPv6
//!   all-nodes multicast on interface IFINDEX, answered from the PC's link-local address. Any
//!   interface with an IPv6 link-local address stands in for the cable (multicast loops back).

use glam::{DQuat, DVec3};
use openlink_client::{Client, TrackingSource};
use openlink_protocol::{
    buttons, Batteries, BatteryState, Codec, ControllerModel, ControllerInput, ControllerState, Fov, HapticPulse, HeadsetInfo, Motion,
    MotionFlags, Pose, TrackingSample,
};
use std::f64::consts::{PI, TAU};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::AtomicBool;

struct Mock {
    start_ns: i64,
    delay_ns: i64,
    spin_tilted: bool,
    /// Head yaw oscillation: amplitude (rad) and frequency (Hz).
    yaw: (f64, f64),
    /// Jump between the yaw extremes instead of oscillating smoothly.
    yaw_steps: bool,
    /// Controllers hold still (world-fixed reference points for checking video against poses).
    still_controllers: bool,
}

fn motion(p: DVec3, q: DQuat, v: DVec3, w: DVec3) -> Motion {
    let q = q.normalize();
    Motion {
        pose: Pose {
            position: p.as_vec3().to_array(),
            orientation: q.as_quat().to_array(),
        },
        linear_velocity: v.as_vec3().to_array(),
        angular_velocity: w.as_vec3().to_array(),
        flags: MotionFlags::ALL,
    }
}

impl Mock {
    fn controller(&self, t: f64, side: f64) -> ControllerState {
        let center = DVec3::new(0.25 * side, 1.25, -0.35);
        let m = if self.spin_tilted {
            let axis = DVec3::new(0.5, 0.7, 0.3 * side).normalize();
            let omega = 6.0;
            let q0 = DQuat::from_rotation_x(PI / 2.0) * DQuat::from_rotation_z(0.4);
            let q = DQuat::from_axis_angle(axis, omega * t) * q0;
            motion(center, q, DVec3::ZERO, axis * omega)
        } else {
            // theta(t) = A sin(wt): a vertical saber swing pivoting around the elbow.
            let (a, f, r) = (if self.still_controllers { 0.0 } else { 1.2 }, 1.5 + 0.1 * side, 0.18);
            let wt = TAU * f * t;
            let theta = a * wt.sin();
            let theta_dot = a * TAU * f * wt.cos();
            let p = center + r * DVec3::new(0.0, theta.sin(), -theta.cos());
            let v = r * theta_dot * DVec3::new(0.0, theta.cos(), theta.sin());
            motion(
                p,
                DQuat::from_rotation_x(theta),
                v,
                DVec3::new(theta_dot, 0.0, 0.0),
            )
        };
        let pressed = (t * 2.0).fract() < 0.5;
        ControllerState {
            motion: m,
            input: ControllerInput {
                buttons: if pressed { buttons::TRIGGER_TOUCH } else { 0 },
                trigger: if pressed { 1.0 } else { 0.0 },
                grip: 0.0,
                thumbstick: [0.0, 0.0],
            },
        }
    }
}

impl TrackingSource for Mock {
    fn info(&self) -> HeadsetInfo {
        let left = Fov {
            angle_left: -0.90,
            angle_right: 0.75,
            angle_up: 0.82,
            angle_down: -0.88,
        };
        let right = Fov {
            angle_left: -0.75,
            angle_right: 0.90,
            ..left
        };
        HeadsetInfo {
            model: "Meta Quest 3 (mock)".into(),
            serial: "MOCK0001".into(),
            eye_width: 2064,
            eye_height: 2208,
            refresh_rates: vec![72.0, 80.0, 90.0, 120.0],
            current_refresh_rate: 90.0,
            ipd_m: 0.064,
            fov: [left, right],
            decoders: vec![Codec::H264, Codec::H265, Codec::Av1],
        }
    }

    fn sample(&mut self, now_ns: i64) -> TrackingSample {
        let sample_time_ns = now_ns - self.delay_ns;
        let t = (sample_time_ns - self.start_ns) as f64 * 1e-9;
        let (amp, f) = self.yaw;
        let (yaw, yaw_dot) = if self.yaw_steps {
            // Hold at -amp, then +amp, each for half a period: no velocity to predict with.
            (if (t * f).fract() < 0.5 { -amp } else { amp }, 0.0)
        } else {
            (amp * (TAU * f * t).sin(), amp * TAU * f * (TAU * f * t).cos())
        };
        TrackingSample {
            sample_time_ns,
            hmd: motion(
                DVec3::new(0.0, 1.7, 0.0),
                DQuat::from_rotation_y(yaw),
                DVec3::ZERO,
                DVec3::Y * yaw_dot,
            ),
            controllers: [
                Some(self.controller(t, -1.0)),
                Some(self.controller(t, 1.0)),
            ],
        }
    }

    /// Headset charging and filling up over ten minutes, left controller draining, right
    /// controller without a reading (as on a runtime that cannot report controllers).
    fn battery(&mut self) -> Option<Batteries> {
        let t = (openlink_protocol::time::monotonic_ns() - self.start_ns) as f32 * 1e-9;
        Some(Batteries {
            hmd: Some(BatteryState { level: (0.2 + t / 600.0).min(1.0), charging: true }),
            controllers: [Some(BatteryState { level: (0.9 - t / 600.0).max(0.0), charging: false }), None],
        })
    }

    /// A 2.5 x 2 m boundary around the origin.
    fn play_area(&mut self) -> Option<openlink_protocol::PlayArea> {
        Some(openlink_protocol::PlayArea::centered(2.5, 2.0))
    }

    /// Touch Plus, as a Quest 3 has.
    fn controllers(&mut self) -> Option<[Option<ControllerModel>; 2]> {
        Some([Some(ControllerModel::QuestPlus); 2])
    }

    fn haptics(&mut self, p: HapticPulse) {
        log::info!(
            "haptics: {:?} {:.0} ms @ {:.0} Hz, amp {:.2}",
            p.hand,
            p.duration_s * 1e3,
            p.frequency_hz,
            p.amplitude
        );
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut args = std::env::args().skip(1);
    let mut server = format!("127.0.0.1:{}", openlink_protocol::SERVER_PORT);
    let mut rate = 500.0;
    let mut delay_ms = 0.0;
    let mut spin_tilted = false;
    let mut video_out: Option<String> = None;
    let mut poses_out: Option<String> = None;
    let (mut yaw_deg, mut yaw_hz) = (8.6, 0.2);
    let mut yaw_steps = false;
    let mut still_controllers = false;
    let mut audio_out: Option<String> = None;
    let mut mic_tone = false;
    let mut usb = false;
    let mut usb_network: Option<u32> = None;
    let mut video_loss = 0.0f32;
    let mut give_up: Option<f32> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--rate" => rate = args.next().and_then(|v| v.parse().ok()).expect("--rate HZ"),
            "--delay-ms" => {
                delay_ms = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--delay-ms MS")
            }
            "--spin-tilted" => spin_tilted = true,
            "--video-out" => video_out = Some(args.next().expect("--video-out PATH")),
            "--poses-out" => poses_out = Some(args.next().expect("--poses-out PATH")),
            "--yaw-deg" => yaw_deg = args.next().and_then(|v| v.parse().ok()).expect("--yaw-deg DEG"),
            "--yaw-steps" => yaw_steps = true,
            "--still-controllers" => still_controllers = true,
            "--audio-out" => audio_out = Some(args.next().expect("--audio-out PATH")),
            "--mic-tone" => mic_tone = true,
            "--usb" => usb = true,
            "--usb-network" => usb_network = Some(args.next().and_then(|v| v.parse().ok()).expect("--usb-network IFINDEX")),
            // Throw away this percentage of the video datagrams, as a lossy network would.
            "--video-loss" => video_loss = args.next().and_then(|v| v.parse().ok()).expect("--video-loss PERCENT"),
            "--give-up" => give_up = Some(args.next().and_then(|v| v.parse().ok()).expect("--give-up SECONDS")),
            "--yaw-hz" => yaw_hz = args.next().and_then(|v| v.parse().ok()).expect("--yaw-hz HZ"),
            "-h" | "--help" => {
                println!(
                    "usage: mock-headset [SERVER_ADDR] [--rate HZ] [--delay-ms MS] [--spin-tilted] [--video-out PATH] [--video-loss PERCENT]"
                );
                return;
            }
            other => server = other.to_string(),
        }
    }
    let addr: SocketAddr = server
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .unwrap_or_else(|| panic!("cannot resolve {server}"));
    let mut mock = Mock {
        start_ns: openlink_protocol::time::monotonic_ns(),
        delay_ns: (delay_ms * 1e6) as i64,
        spin_tilted,
        yaw: (f64::to_radians(yaw_deg), yaw_hz),
        yaw_steps,
        still_controllers,
    };
    // Through the USB tunnel's PC end directly, as the Quest app reaches it through adb.
    let mut _tunnel = None;
    let addr = if usb {
        let tunnel = SocketAddr::new(addr.ip(), openlink_protocol::usb::TUNNEL_PORT);
        let opened = openlink_client::UsbTunnel::open(tunnel, std::time::Duration::from_secs(2))
            .expect("open socket")
            .unwrap_or_else(|| {
                panic!("no USB tunnel at TCP {tunnel} (is the server in USB cable mode, with the ADB fallback on?)")
            });
        _tunnel.insert(opened).addr()
    } else if let Some(scope_id) = usb_network {
        openlink_client::discover_usb(&mock.info(), scope_id, std::time::Duration::from_secs(3))
            .expect("open socket")
            .unwrap_or_else(|| panic!("no server answered on interface {scope_id} (is it in USB cable mode?)"))
            .addr
    } else {
        addr
    };

    let mut client = Client::connect(addr).expect("open socket");
    client.simulate_video_loss(video_loss);
    if let Some(seconds) = give_up {
        client.give_up_after(std::time::Duration::from_secs_f32(seconds));
    }
    log::info!(
        "mock headset -> {addr} at {rate} Hz (delay {delay_ms} ms, spin_tilted {spin_tilted})"
    );
    let frames = client.video_frames().expect("video receiver");
    let state = client.state();
    std::thread::spawn(move || video_sink(frames, state, video_out, poses_out));
    let (speakers, mic, state) = (client.speakers(), client.microphone().expect("open socket"), client.state());
    std::thread::spawn(move || audio_device(speakers, mic, state, audio_out, mic_tone));
    let stop = AtomicBool::new(false);
    client.run(&mut mock, rate, &stop);
}

/// Stands in for the decoder: optionally writes the stream, and logs what arrives.
fn video_sink(
    frames: std::sync::mpsc::Receiver<openlink_protocol::video::Frame>,
    state: std::sync::Arc<std::sync::Mutex<openlink_client::ClientState>>,
    out: Option<String>,
    poses_out: Option<String>,
) {
    use std::io::Write;
    let mut file = out.map(|p| std::fs::File::create(&p).unwrap_or_else(|e| panic!("{p}: {e}")));
    let mut poses = poses_out.map(|p| std::fs::File::create(&p).unwrap_or_else(|e| panic!("{p}: {e}")));
    let (mut since, mut count, mut bytes, mut idrs) = (std::time::Instant::now(), 0u32, 0usize, 0u32);
    for f in frames {
        if let Some(file) = &mut file {
            file.write_all(&f.bitstream).expect("write video");
        }
        if let Some(poses) = &mut poses {
            let p = f.info.render_pose;
            let (t, q) = (p.position, p.orientation);
            writeln!(poses, "{} {} {} {} {} {} {} {}", f.info.present_ns, t[0], t[1], t[2], q[0], q[1], q[2], q[3])
                .expect("write poses");
        }
        count += 1;
        bytes += f.bitstream.len();
        idrs += f.info.idr as u32;
        let elapsed = since.elapsed().as_secs_f64();
        if elapsed >= 5.0 {
            let st = state.lock().unwrap().clone();
            let p = f.info.render_pose;
            log::info!(
                "video: {:.1} fps, {:.1} Mbit/s, {idrs} IDR, total {} frames / {} rebuilt by FEC / {} lost / {} dropped / {} overflow, {} of {} datagrams lost; render pose {:.2?} {:.3?}",
                count as f64 / elapsed,
                bytes as f64 * 8.0 / elapsed / 1e6,
                st.video.frames,
                st.video.recovered_frames,
                st.video.lost_frames,
                st.video.dropped_frames,
                st.video_overflow,
                st.video.shards_lost,
                st.video.shards,
                p.position,
                p.orientation,
            );
            (since, count, bytes, idrs) = (std::time::Instant::now(), 0, 0, 0);
        }
    }
}

/// Stands in for the headset's audio: plays game audio out in real time (logging what it
/// hears) and records a tone or silence as the microphone, 5 ms at a time.
fn audio_device(
    speakers: std::sync::Arc<std::sync::Mutex<openlink_protocol::audio::JitterBuffer>>,
    mut mic: openlink_client::MicSender,
    state: std::sync::Arc<std::sync::Mutex<openlink_client::ClientState>>,
    out: Option<String>,
    tone: bool,
) {
    use openlink_protocol::audio::{SAMPLE_RATE, SPEAKER_CHANNELS};
    use std::io::Write;
    use std::time::{Duration, Instant};
    const BLOCK: usize = 240;
    let mut file = out.map(|p| std::fs::File::create(&p).unwrap_or_else(|e| panic!("{p}: {e}")));
    let mut buf = vec![0i16; BLOCK * SPEAKER_CHANNELS];
    let (mut phase, mut peak, mut sum_sq, mut n) = (0f64, 0i16, 0f64, 0u64);
    let period = Duration::from_secs_f64(BLOCK as f64 / SAMPLE_RATE as f64);
    let (mut next, mut since) = (Instant::now(), Instant::now());
    loop {
        let cfg = state.lock().unwrap().welcome.clone();
        speakers.lock().unwrap().pop(&mut buf);
        if let Some(f) = &mut file {
            let bytes: Vec<u8> = buf.iter().flat_map(|s| s.to_le_bytes()).collect();
            f.write_all(&bytes).expect("write audio");
        }
        for &s in &buf {
            peak = peak.max(s.saturating_abs());
            sum_sq += (s as f64).powi(2);
        }
        n += buf.len() as u64;
        if cfg.as_ref().is_some_and(|c| c.microphone) {
            mic.send((0..BLOCK).map(|_| {
                phase = (phase + TAU * 440.0 / SAMPLE_RATE as f64) % TAU;
                if tone { (phase.sin() * 8000.0) as i16 } else { 0 }
            }));
        }
        if since.elapsed() >= Duration::from_secs(5) {
            if cfg.is_some_and(|c| c.speakers) {
                let st = speakers.lock().unwrap().stats;
                let rms = (sum_sq / n.max(1) as f64).sqrt();
                log::info!(
                    "audio: rms {:.1} dBFS, peak {:.1} dBFS; buffered {:.1} ms; {} packets, {} lost, {} late, {} underruns, {} dropped / {} repeated frames",
                    20.0 * (rms / 32768.0).max(1e-9).log10(),
                    20.0 * (peak as f64 / 32768.0).max(1e-9).log10(),
                    speakers.lock().unwrap().level() as f64 * 1e3 / SAMPLE_RATE as f64,
                    st.packets, st.lost, st.late, st.underruns, st.dropped_frames, st.repeated_frames,
                );
            }
            (peak, sum_sq, n, since) = (0, 0.0, 0, Instant::now());
        }
        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}
