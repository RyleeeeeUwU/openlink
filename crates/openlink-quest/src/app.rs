//! The app: OpenXR session and frame loop on the main thread, with a tracking/network thread
//! and a decoder thread beside it.
//!
//! Each displayed frame is the newest decoded picture, submitted as a projection layer at the
//! eye poses SteamVR rendered it with. The Quest compositor reprojects it to where the head is
//! now, so head motion stays smooth even when the stream lags.
//!
//! While no PC is connected, a line of text says so instead (`status`). A PC that goes silent
//! keeps its last picture on screen for [`GONE_AFTER`]; then the connection is given up and the
//! search for a PC starts over, by any of the ways there are.

use crate::decoder::{self, Output};
use crate::egl;
use crate::play_space::{self, PlayOrigin};
use crate::render::Renderer;
use crate::status::StatusScreen;
use crate::tracking::{Actions, XrTracking};
use android_activity::{AndroidApp, InputStatus, MainEvent, PollEvent};
use glam::{Quat, Vec3};
use openlink_client::pacing::{Correction, DisplayPeriod};
use openlink_client::status::{Phase, Via, CONNECTING_SHOWN, GONE_AFTER};
use openlink_client::{Client, ClientState, FrameReporter};
use openlink_protocol::{Fov, HeadsetInfo, Pose, Sharpening};
use openxr as xr;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xr::sys::CompositionLayerSettingsFlagsFB as LayerFilter;

const TRACKING_HZ: f64 = 500.0;
/// `adb shell setprop debug.openlink.server 192.168.1.10` skips LAN discovery.
const SERVER_PROPERTY: &str = "debug.openlink.server";
const GL_SRGB8_ALPHA8: u32 = 0x8C43;

struct Eye {
    swapchain: xr::Swapchain<xr::OpenGlEs>,
    images: Vec<u32>,
    width: i32,
    height: i32,
}

pub fn run(app: &AndroidApp) -> Result<(), String> {
    fn e(what: &'static str) -> impl Fn(xr::sys::Result) -> String {
        move |err| format!("{what}: {err}")
    }

    // SAFETY: the JavaVM and Activity pointers come from android-activity and outlive the app.
    let platform = unsafe { xr::AndroidPlatformInfo::new(app.vm_as_ptr(), app.activity_as_ptr()) };
    // SAFETY: loading the Khronos loader bundled in the APK.
    let entry = unsafe { xr::Entry::load(&platform) }.map_err(|err| format!("OpenXR loader: {err}"))?;
    let available = entry.enumerate_extensions().map_err(e("extensions"))?;
    let mut exts = xr::ExtensionSet::default();
    exts.khr_android_create_instance = true;
    exts.khr_opengl_es_enable = true;
    exts.khr_convert_timespec_time = available.khr_convert_timespec_time;
    exts.fb_display_refresh_rate = available.fb_display_refresh_rate;
    exts.ext_performance_settings = available.ext_performance_settings;
    exts.fb_composition_layer_settings = available.fb_composition_layer_settings;
    exts.ext_interaction_profile_battery_state_display = available.ext_interaction_profile_battery_state_display;
    // Interaction profiles that tell Touch Plus and Touch Pro apart from Quest 2 Touch.
    exts.meta_touch_controller_plus = available.meta_touch_controller_plus;
    exts.fb_touch_controller_pro = available.fb_touch_controller_pro;
    log::info!(
        "controller battery: {}",
        if available.ext_interaction_profile_battery_state_display { "reported" } else { "not available from this runtime" }
    );
    let instance = entry
        .create_instance(
            &xr::ApplicationInfo {
                application_name: "OpenLink",
                application_version: 1,
                engine_name: "OpenLink",
                engine_version: 1,
                api_version: xr::Version::new(1, 0, 0),
            },
            &exts,
            &[],
            &platform,
        )
        .map_err(e("xrCreateInstance"))?;
    let system = instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY).map_err(e("xrGetSystem"))?;
    let props = instance.system_properties(system).map_err(e("system properties"))?;
    log::info!("OpenXR runtime on {}", props.system_name);
    let _ = instance.graphics_requirements::<xr::OpenGlEs>(system).map_err(e("GLES requirements"))?;

    crate::audio::request_microphone_permission(app);
    crate::wifi::hold_low_latency_lock(app);

    let egl = egl::Context::new()?;
    let mut renderer = Renderer::new(egl.gl())?;
    // SAFETY: a valid, current GLES context on this thread.
    let (session, mut waiter, mut stream) = unsafe {
        instance.create_session::<xr::OpenGlEs>(
            system,
            &xr::opengles::SessionCreateInfo::Android {
                display: egl.display.as_ptr(),
                config: egl.config.as_ptr(),
                context: egl.context.as_ptr(),
            },
        )
    }
    .map_err(e("xrCreateSession"))?;

    let actions = Actions::new(&instance).map_err(e("actions"))?;
    session.attach_action_sets(&[&actions.set]).map_err(e("attach actions"))?;
    let mut actions = Some(actions);
    let stage = session
        .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
        .map_err(e("stage space"))?;
    // Where the user last recentred (at eye height); with STAGE's floor it makes the play space.
    let local = session
        .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
        .map_err(e("local space"))?;
    // Tracking and the pictures' layer are in the play space (see `play_space`). It is STAGE
    // until LOCAL has been located once.
    let origin = Arc::new(PlayOrigin::default());
    let mut play = play_space::create(&session, xr::Posef::IDENTITY).map_err(e("play space"))?;
    let mut origin_checked: Option<std::time::Instant> = None;
    let mut session_began: Option<std::time::Instant> = None;
    let views = instance
        .enumerate_view_configuration_views(system, xr::ViewConfigurationType::PRIMARY_STEREO)
        .map_err(e("view configuration"))?;
    // Head pose, for checking frames' render poses against where the head really is.
    let head = session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .map_err(e("view space"))?;
    let recommended = (views[0].recommended_image_rect_width, views[0].recommended_image_rect_height);
    // Sized to the stream once the server says what it sends, so pictures are not resampled twice.
    let mut eyes: Vec<Eye> = Vec::new();

    let mut refresh_rates = vec![72.0];
    if exts.fb_display_refresh_rate {
        if let Ok(r) = session.enumerate_display_refresh_rates() {
            refresh_rates = r;
        }
        // Quest 3 on Horizon OS v2.7 runs at up to 207 Hz (240 Hz in developer mode, with display scaling), but its
        // runtime never lists those rates: not at OpenXR API version 1.0.0, 1.0.63 or 1.1.63,
        // although Meta documents 1.0.63+ as enough. It does accept them when requested
        // (against the spec, which says an unlisted rate must be refused). So ask for each and
        // keep the ones it takes, then go back to where it was; a runtime that follows the
        // spec refuses them all and nothing changes.
        let before = current_rate(&session, true);
        let mut probed = Vec::new();
        for &hz in openlink_protocol::high_refresh_rates(&props.system_name) {
            if !refresh_rates.contains(&hz) && session.request_display_refresh_rate(hz).is_ok() {
                probed.push(hz);
                refresh_rates.push(hz);
            }
        }
        if !probed.is_empty() {
            let _ = session.request_display_refresh_rate(before);
        }
        log::info!("display refresh rates {refresh_rates:?} (accepted beyond the runtime's list: {probed:?})");
    }

    let mut session_running = false;
    let link = Arc::new(Link::default());
    let mut status = StatusScreen::new(app.clone(), egl.gl());
    // The connection whose pictures are shown, and whether it has taken over from the text.
    let mut shown_from: Option<Arc<Connected>> = None;
    let mut taken_over = false;
    let mut last_present_ns = None;
    let mut applied_rate: Option<f32> = None;
    // When the rate was last asked for, to ask again while the display has not followed.
    let mut rate_requested_at = std::time::Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let mut ipd = 0.063f32;
    let mut fov = [xr::Fovf::default(); 2];
    let mut event_storage = xr::EventDataBuffer::new();
    let mut quit = false;
    let mut stats = Stats::default();
    let mut display_period = DisplayPeriod::default();
    // Debug: `adb shell setprop debug.openlink.swap_eyes 1` shows each eye the other's picture.
    let swap_eyes = system_property("debug.openlink.swap_eyes").as_deref() == Some("1");
    let (mut frozen, mut freeze_checked) = (false, std::time::Instant::now());
    let mut debug_filter = debug_layer_filter();
    let mut layer_flags = layer_filter(debug_filter, Sharpening::Off);
    log::info!("compositor layer filters available: {}", exts.fb_composition_layer_settings);
    if swap_eyes {
        log::warn!("debug: eyes swapped");
    }

    while !quit {
        // Android lifecycle. Block only while the session is idle.
        let timeout = if session_running { Some(Duration::ZERO) } else { Some(Duration::from_millis(100)) };
        app.poll_events(timeout, |event| {
            if let PollEvent::Main(MainEvent::Destroy) = event {
                quit = true;
            }
        });
        // Android delivers key presses (the volume buttons among them) to the app first and
        // waits for each to be finished. The controllers come through OpenXR, so none is ours:
        // handing them back unhandled lets the system change the volume and show its overlay.
        // Left unread, the volume keys did nothing and Android reported the app as not
        // responding after 5 s ("Input dispatching timed out ... Waited 5000ms for KeyEvent").
        if let Ok(mut input) = app.input_events_iter() {
            while input.next(|_| InputStatus::Unhandled) {}
        }

        // OpenXR lifecycle.
        while let Some(event) = instance.poll_event(&mut event_storage).map_err(e("poll event"))? {
            use xr::Event::*;
            match event {
                SessionStateChanged(s) => {
                    log::info!("session state {:?}", s.state());
                    match s.state() {
                        xr::SessionState::READY => {
                            session.begin(xr::ViewConfigurationType::PRIMARY_STEREO).map_err(e("xrBeginSession"))?;
                            session_running = true;
                            session_began.get_or_insert_with(std::time::Instant::now);
                            request_sustained_performance(&instance, &session);
                        }
                        xr::SessionState::STOPPING => {
                            session.end().map_err(e("xrEndSession"))?;
                            session_running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => quit = true,
                        _ => {}
                    }
                }
                // Holding the Meta button recentres LOCAL (and redrawing the boundary moves
                // STAGE); the play space is re-read right away and then follows.
                ReferenceSpaceChangePending(c) => {
                    log::info!("{:?} space changing (recentre or new boundary)", c.reference_space_type());
                    origin_checked = None;
                }
                DisplayRefreshRateChangedFB(r) => {
                    log::info!("display switched from {} to {} Hz", r.from_display_refresh_rate(), r.to_display_refresh_rate());
                }
                InstanceLossPending(_) => quit = true,
                _ => {}
            }
        }
        if !session_running {
            continue;
        }

        let state = waiter.wait().map_err(e("xrWaitFrame"))?;
        let woke_ns = openlink_protocol::time::monotonic_ns();
        let client = link.connected();
        if client.as_ref().map(Arc::as_ptr) != shown_from.as_ref().map(Arc::as_ptr) {
            // Another connection, or none any more: nothing of the last one stays.
            renderer.clear(&egl);
            last_present_ns = None;
            taken_over = false;
            shown_from = client.clone();
            crate::tracking::HEAD_TIMING.lock().unwrap().forget_samples();
        }
        // Measure the display's real period (display times span whole periods, even across
        // skipped frames) and pace SteamVR to it.
        let shown_ns = state.predicted_display_time.as_nanos();
        if let Some(period) = display_period.frame(shown_ns, state.predicted_display_period.as_nanos()) {
            if let Some(c) = &client {
                c.reporter.display_period(period);
            }
        }
        stream.begin().map_err(e("xrBeginFrame"))?;

        // Follow recentres: re-read where LOCAL is on the boundary's floor a few times a second.
        if origin_checked.is_none_or(|t| t.elapsed() >= Duration::from_millis(250)) {
            origin_checked = Some(std::time::Instant::now());
            if let Ok(loc) = local.locate(&stage, state.predicted_display_time) {
                let valid = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
                if loc.location_flags.contains(valid) && origin.update(loc.pose) {
                    let (generation, o) = origin.get();
                    log::info!(
                        "play space {generation}: origin ({:.2}, {:.2}) m on the boundary's floor, heading {:.1} degrees",
                        o.position.x,
                        o.position.z,
                        2.0 * o.orientation.y.atan2(o.orientation.w).to_degrees()
                    );
                    match play_space::create(&session, o) {
                        Ok(space) => play = space,
                        Err(err) => log::warn!("cannot rebuild the play space: {err}"),
                    }
                }
            }
        }

        // Once the views are known, the headset can describe itself and connect.
        // And once the play space is known (or LOCAL could not be located for a while), so the
        // first poses SteamVR sees are not in a space about to move.
        let origin_ready = origin.known() || session_began.is_some_and(|t| t.elapsed() > Duration::from_secs(3));
        if actions.is_some() && origin_ready {
            if let Ok((flags, v)) =
                session.locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, state.predicted_display_time, &play)
            {
                if flags.contains(xr::ViewStateFlags::POSITION_VALID) && v.len() == 2 {
                    let (a, b) = (v[0].pose.position, v[1].pose.position);
                    ipd = Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z).length().clamp(0.05, 0.08);
                    fov = [v[0].fov, v[1].fov];
                    let info = HeadsetInfo {
                        model: props.system_name.clone(),
                        serial: format!("OpenLink-{:x}", props.system_id.into_raw()),
                        eye_width: recommended.0,
                        eye_height: recommended.1,
                        refresh_rates: refresh_rates.clone(),
                        current_refresh_rate: current_rate(&session, exts.fb_display_refresh_rate),
                        ipd_m: ipd,
                        fov: fov.map(|f| Fov {
                            angle_left: f.angle_left,
                            angle_right: f.angle_right,
                            angle_up: f.angle_up,
                            angle_down: f.angle_down,
                        }),
                        decoders: decoder::supported(),
                    };
                    log::info!("headset: {info:?}");
                    let actions = actions.take().unwrap();
                    let (play_generation, play_origin) = origin.get();
                    let tracking = XrTracking {
                        session: session.clone().into_any_graphics(),
                        play: play_space::create(&session, play_origin).map_err(e("play space"))?,
                        origin: origin.clone(),
                        play_generation,
                        play_area: None,
                        view: session
                            .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
                            .map_err(e("view space"))?,
                        grips: [actions.grip_space(&session, 0).map_err(e("grip space"))?, actions.grip_space(&session, 1).map_err(e("grip space"))?],
                        actions,
                        instance: instance.clone(),
                        info,
                        last_hmd: None,
                        lost_hmd: (0, None),
                        app: app.clone(),
                    };
                    start_client(app.clone(), tracking, link.clone(), stop.clone());
                }
            }
        }

        // Follow the refresh rate the server streams at.
        let welcome = client.as_ref().and_then(|c| c.state.lock().unwrap().welcome.clone());
        if welcome.is_some() && client.as_ref().is_some_and(|c| c.since.elapsed() >= CONNECTING_SHOWN) {
            taken_over = true;
        }
        if let Some(cfg) = &welcome {
            let filter = layer_filter(debug_filter, cfg.sharpening);
            if filter != layer_flags {
                log::info!("compositor layer filter: {filter:?}");
                layer_flags = filter;
            }
            let size = (cfg.eye_width as i32, cfg.eye_height as i32);
            if eyes.first().is_none_or(|e| (e.width, e.height) != size) {
                eyes = [0, 1].map(|_| create_eye(&session, size)).into_iter().collect::<Result<_, _>>()?;
                log::info!("eye swapchains {}x{}", size.0, size.1);
            }
        }
        if let Some(cfg) = welcome {
            let retry = applied_rate == Some(cfg.refresh_rate)
                && rate_requested_at.elapsed() >= Duration::from_secs(1)
                && (current_rate(&session, exts.fb_display_refresh_rate) - cfg.refresh_rate).abs() >= 0.5;
            if retry {
                log::warn!(
                    "display still at {} Hz, not the requested {} Hz; asking again",
                    current_rate(&session, true),
                    cfg.refresh_rate
                );
            }
            if exts.fb_display_refresh_rate && (applied_rate != Some(cfg.refresh_rate) || retry) {
                rate_requested_at = std::time::Instant::now();
                match session.request_display_refresh_rate(cfg.refresh_rate) {
                    Ok(()) => {
                        log::info!("display refresh rate {} Hz", cfg.refresh_rate);
                        // Measure the new rate's period from scratch, not across the switch.
                        display_period = DisplayPeriod::default();
                    }
                    Err(err) => log::warn!("cannot switch to {} Hz: {err}", cfg.refresh_rate),
                }
                applied_rate = Some(cfg.refresh_rate);
            }
        }

        // Debug: `adb shell setprop debug.openlink.freeze 1` holds the current picture, still
        // submitted at its render pose. With working reprojection the frozen world stays put
        // as the head turns.
        if freeze_checked.elapsed() > Duration::from_millis(500) {
            freeze_checked = std::time::Instant::now();
            let now = system_property("debug.openlink.freeze").as_deref() == Some("1");
            if now != frozen {
                log::warn!("debug: picture {}", if now { "frozen" } else { "live" });
            }
            frozen = now;
            debug_filter = debug_layer_filter();
        }
        let period_ns = state.predicted_display_period.as_nanos();
        let latest = client.as_ref().filter(|_| !frozen).and_then(|c| c.output.next(woke_ns, period_ns));
        stats.frames_since_new += 1;
        if let Some((_, p)) = &latest {
            stats.slack_ms.push((openlink_protocol::time::monotonic_ns() - p.decoded_ns) as f32 * 1e-6);
            stats.cadence(p.info.present_ns);
        }
        stats.displayed += 1;
        stats.new_pictures += latest.is_some() as u32;
        let shown = renderer.update(&egl, latest);
        if let Some(c) = &client {
            if let Some(correction) = c.output.correction(period_ns) {
                stats.phase = Some(correction);
                c.reporter.vsync_shift(correction.shift_ns);
            }
        }
        stats.period_ms = period_ns as f32 * 1e-6;
        stats.report(client.as_deref());
        let Some(picture) = shown.filter(|_| state.should_render && !eyes.is_empty()) else {
            let text = if taken_over {
                status.hide();
                None
            } else if state.should_render {
                let head = head.locate(&play, state.predicted_display_time).ok();
                status.layer(&session, &play, head, link.phase())
            } else {
                None
            };
            let layers: &[&xr::CompositionLayerBase<xr::OpenGlEs>] = match &text {
                Some(layer) => &[layer],
                None => &[],
            };
            stream.end(state.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, layers).map_err(e("xrEndFrame"))?;
            continue;
        };
        if !taken_over || status.visible() {
            taken_over = true;
            status.hide();
        }

        for (i, eye) in eyes.iter_mut().enumerate() {
            let index = eye.swapchain.acquire_image().map_err(e("acquire swapchain image"))?;
            eye.swapchain.wait_image(xr::Duration::INFINITE).map_err(e("wait swapchain image"))?;
            let source = if swap_eyes { 1 - i } else { i };
            renderer.draw(source, eye.images[index as usize], eye.width, eye.height);
            eye.swapchain.release_image().map_err(e("release swapchain image"))?;
        }
        let info = picture.info;
        if last_present_ns != Some(info.present_ns) {
            last_present_ns = Some(info.present_ns);
            let seen_ns = monotonic_ns(&instance, state.predicted_display_time);
            stats.head_age_ms.extend(
                crate::tracking::HEAD_TIMING.lock().unwrap().seen(&info.render_pose, seen_ns).map(|ns| ns as f32 * 1e-6),
            );
            if let Ok((loc, vel)) = head.relate(&play, state.predicted_display_time) {
                stats.pose_error(&info.render_pose, &loc.pose, &vel);
            }
            if let Some(c) = &client {
                c.reporter.displayed(
                    info.present_ns,
                    picture.received_ns,
                    picture.queued_ns,
                    picture.decoded_ns,
                    seen_ns,
                );
            }
        }
        let poses = eye_poses(&info.render_pose, ipd);
        let views: Vec<_> = (0..2)
            .map(|i| {
                xr::CompositionLayerProjectionView::new().pose(poses[i]).fov(fov[i]).sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(&eyes[i].swapchain)
                        .image_rect(xr::Rect2Di {
                            offset: xr::Offset2Di { x: 0, y: 0 },
                            extent: xr::Extent2Di { width: eyes[i].width, height: eyes[i].height },
                        }),
                )
            })
            .collect();
        let layer = xr::CompositionLayerProjection::new().space(&play).views(&views);
        // How the runtime's compositor filters the layer onto the display (see `layer_filter`).
        let settings = xr::sys::CompositionLayerSettingsFB {
            ty: xr::sys::CompositionLayerSettingsFB::TYPE,
            next: std::ptr::null(),
            layer_flags,
        };
        let layer = if exts.fb_composition_layer_settings && layer_flags != LayerFilter::EMPTY {
            let mut raw = layer.into_raw();
            raw.next = (&raw const settings).cast();
            // SAFETY: the same layer with `settings` chained; it and the views it points to
            // outlive the xrEndFrame call below.
            unsafe { xr::CompositionLayerProjection::from_raw(raw) }
        } else {
            layer
        };
        stream
            .end(state.predicted_display_time, xr::EnvironmentBlendMode::OPAQUE, &[&layer])
            .map_err(e("xrEndFrame"))?;
    }
    stop.store(true, Ordering::Release);
    Ok(())
}

/// A connection to a PC, from finding it to giving it up.
struct Connected {
    state: Arc<Mutex<ClientState>>,
    reporter: FrameReporter,
    /// Its decoded pictures.
    output: Arc<Output>,
    since: Instant,
}

/// What the connection's thread tells the render loop.
#[derive(Default)]
struct Link {
    phase: Mutex<Phase>,
    connected: Mutex<Option<Arc<Connected>>>,
}

impl Link {
    fn phase(&self) -> Phase {
        *self.phase.lock().unwrap()
    }

    fn connected(&self) -> Option<Arc<Connected>> {
        self.connected.lock().unwrap().clone()
    }

    fn set(&self, phase: Phase, connected: Option<Connected>) {
        *self.phase.lock().unwrap() = phase;
        *self.connected.lock().unwrap() = connected.map(Arc::new);
    }
}

fn create_eye(session: &xr::Session<xr::OpenGlEs>, (width, height): (i32, i32)) -> Result<Eye, String> {
    let (swapchain, images) = create_swapchain(session, (width, height))?;
    Ok(Eye { swapchain, images, width, height })
}

/// A swapchain to draw into, and its images' GL textures.
pub fn create_swapchain(
    session: &xr::Session<xr::OpenGlEs>,
    (width, height): (i32, i32),
) -> Result<(xr::Swapchain<xr::OpenGlEs>, Vec<u32>), String> {
    let swapchain = session
        .create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
            format: GL_SRGB8_ALPHA8,
            sample_count: 1,
            width: width as u32,
            height: height as u32,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        })
        .map_err(|err| format!("swapchain: {err}"))?;
    let images = swapchain.enumerate_images().map_err(|err| format!("swapchain images: {err}"))?;
    Ok((swapchain, images))
}

/// `XrTime` -> `CLOCK_MONOTONIC` nanoseconds (the clock the protocol uses).
fn monotonic_ns(instance: &xr::Instance, t: xr::Time) -> i64 {
    let Some(ext) = instance.exts().khr_convert_timespec_time else { return t.as_nanos() };
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid instance and out pointer.
    let r = unsafe { (ext.convert_time_to_timespec_time)(instance.as_raw(), t, &mut ts) };
    if r.into_raw() < 0 {
        return t.as_nanos();
    }
    ts.tv_sec * 1_000_000_000 + ts.tv_nsec
}

/// Asks for sustained high CPU and GPU clocks. The app's own load is light, so by default the
/// runtime lowered them (CPU often at 1.4 GHz), and the decoder and the threads feeding it slowed
/// and grew jittery: decode time rose from 6 to 10 ms and pictures started missing frames.
fn request_sustained_performance(instance: &xr::Instance, session: &xr::Session<xr::OpenGlEs>) {
    let Some(ext) = instance.exts().ext_performance_settings else {
        log::warn!("XR_EXT_performance_settings unavailable; clocks stay dynamic");
        return;
    };
    for domain in [xr::PerfSettingsDomainEXT::CPU, xr::PerfSettingsDomainEXT::GPU] {
        // SAFETY: valid session and enum values.
        let r = unsafe {
            (ext.perf_settings_set_performance_level)(session.as_raw(), domain, xr::PerfSettingsLevelEXT::SUSTAINED_HIGH)
        };
        if r.into_raw() < 0 {
            log::warn!("cannot raise {domain:?} performance level: {r:?}");
        }
    }
    log::info!("requested sustained high CPU and GPU performance");
}

fn current_rate(session: &xr::Session<xr::OpenGlEs>, ext: bool) -> f32 {
    if ext {
        session.get_display_refresh_rate().unwrap_or(72.0)
    } else {
        72.0
    }
}

/// SteamVR renders each eye at the head pose offset by half the IPD along the head's X axis.
fn eye_poses(head: &Pose, ipd: f32) -> [xr::Posef; 2] {
    let q = Quat::from_array(head.orientation);
    let p = Vec3::from_array(head.position);
    [-0.5f32, 0.5].map(|side| {
        let e = p + q * Vec3::new(side * ipd, 0.0, 0.0);
        xr::Posef {
            orientation: xr::Quaternionf { x: q.x, y: q.y, z: q.z, w: q.w },
            position: xr::Vector3f { x: e.x, y: e.y, z: e.z },
        }
    })
}

/// A PC that was found, and what must stay open to reach it.
struct Server {
    addr: SocketAddr,
    via: Via,
    _tunnel: Option<openlink_client::UsbTunnel>,
}

/// Finds a PC and streams tracking to it on a thread of its own, and starts over when that PC is
/// gone; decoded video and the state of it all go into `link`, audio both ways through AAudio.
fn start_client(app: AndroidApp, mut tracking: XrTracking, link: Arc<Link>, stop: Arc<AtomicBool>) {
    std::thread::Builder::new()
        .name("tracking".into())
        .spawn(move || {
            let mut usb_network = crate::usb_net::UsbNetwork::new(app.clone());
            while let Some(server) = find_server(&tracking.info, &mut usb_network, &stop) {
                log::info!("connecting to {} ({:?})", server.addr, server.via);
                if let Err(err) = stream(&app, &mut tracking, &server, &link, &stop) {
                    log::error!("cannot open a socket: {err}");
                    std::thread::sleep(Duration::from_secs(1));
                }
                link.set(Phase::Waiting, None);
                // The USB network may be gone, and the next PC on another one.
                crate::usb_net::unbind_process();
            }
        })
        .expect("spawn tracking thread");
}

/// Looks for a PC until one answers: over the USB cable, as a USB network link or through ADB,
/// else on the LAN, unless the property names one. `None` once `stop` is set.
fn find_server(info: &HeadsetInfo, usb_network: &mut crate::usb_net::UsbNetwork, stop: &AtomicBool) -> Option<Server> {
    while !stop.load(Ordering::Acquire) {
        if let Some(addr) = server_from_property() {
            return Some(Server { addr, via: Via::Address, _tunnel: None });
        }
        // The USB cable as a network link (NCM, no developer mode needed), once the
        // user has approved it. The process is bound to that network so the client's
        // sockets use it; if no server answers there, it is unbound again for the rest.
        if let Some(link) = usb_network.poll() {
            match crate::usb_net::bind_process(&link) {
                Ok(()) => match openlink_client::discover_usb(info, link.scope_id, Duration::from_secs(1)) {
                    Ok(Some(found)) => {
                        log::info!("server found over the USB network link ({})", link.interface);
                        return Some(Server { addr: found.addr, via: Via::UsbNetwork, _tunnel: None });
                    }
                    Ok(None) => log::info!("USB network link {} is up, but no server answers on it (is the desktop app in USB cable mode?)", link.interface),
                    Err(err) => log::warn!("USB network discovery: {err}"),
                },
                Err(err) => log::warn!("cannot use the USB network link: {err}"),
            }
            crate::usb_net::unbind_process();
        }
        // Then the USB cable through ADB (developer mode): the server in USB cable mode, with
        // its ADB fallback on, forwards this loopback port with `adb reverse`. Without that the
        // connection is refused at once, or accepted by adbd and closed without the greeting.
        let tunnel = SocketAddr::from(([127, 0, 0, 1], openlink_protocol::usb::TUNNEL_PORT));
        match openlink_client::UsbTunnel::open(tunnel, Duration::from_millis(500)) {
            Ok(Some(t)) => {
                log::info!("server found over the USB cable");
                return Some(Server { addr: t.addr(), via: Via::UsbAdb, _tunnel: Some(t) });
            }
            Ok(None) => {}
            Err(err) => log::warn!("USB tunnel: {err}"),
        }
        match openlink_client::discover(info, Duration::from_secs(2)) {
            Ok(Some(found)) => {
                let via = if found.config.hotspot { Via::Hotspot } else { Via::WiFi };
                return Some(Server { addr: found.addr, via, _tunnel: None });
            }
            Ok(None) => log::info!("no OpenLink server found on the LAN yet"),
            Err(err) => {
                log::warn!("discovery: {err}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    None
}

/// Streams with `server` until it was silent for [`GONE_AFTER`] or `stop` is set.
fn stream(
    app: &AndroidApp,
    tracking: &mut XrTracking,
    server: &Server,
    link: &Link,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut client = Client::connect(server.addr)?;
    client.give_up_after(GONE_AFTER);
    let output = Arc::new(Output::default());
    let connected =
        Connected { state: client.state(), reporter: client.frame_reporter()?, output: output.clone(), since: Instant::now() };
    link.set(Phase::Connecting(server.via), Some(connected));
    // This connection's threads end with it. (The decoder's ends with the client's frames.)
    let over = Arc::new(AtomicBool::new(false));
    match client.log_sender() {
        Ok(sender) => crate::logcat::spawn(sender, client.state(), over.clone()),
        Err(err) => log::error!("cannot open a socket for the log: {err}"),
    }
    decoder::spawn(client.video_frames().expect("video receiver"), client.state(), output);
    match client.microphone() {
        Ok(mic) => crate::audio::spawn(app.clone(), client.speakers(), mic, client.state(), over.clone()),
        Err(err) => log::error!("cannot open a socket for the microphone: {err}"),
    }
    client.run(tracking, TRACKING_HZ, stop);
    over.store(true, Ordering::Release);
    Ok(())
}

fn system_property(name: &str) -> Option<String> {
    let name = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 92];
    // SAFETY: PROP_VALUE_MAX is 92 bytes.
    let n = unsafe { libc::__system_property_get(name.as_ptr(), buf.as_mut_ptr().cast()) };
    if n <= 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

/// How the Quest compositor filters our eye images onto the display
/// (`XR_FB_composition_layer_settings`): with the sharpening chosen in the desktop app, unless
/// `adb shell setprop debug.openlink.layer_filter` names a filter, to compare them live.
fn layer_filter(debug: Option<LayerFilter>, sharpening: Sharpening) -> LayerFilter {
    debug.unwrap_or(match sharpening {
        Sharpening::Off => LayerFilter::EMPTY,
        Sharpening::Normal => LayerFilter::NORMAL_SHARPENING,
        Sharpening::Quality => LayerFilter::QUALITY_SHARPENING,
    })
}

/// `debug.openlink.layer_filter`: `none`, `sharpen` (normal), `quality-sharpen`, `supersample` or
/// `quality-supersample`; anything else leaves it to the desktop app.
fn debug_layer_filter() -> Option<LayerFilter> {
    match system_property("debug.openlink.layer_filter").as_deref() {
        Some("none") => Some(LayerFilter::EMPTY),
        Some("sharpen") => Some(LayerFilter::NORMAL_SHARPENING),
        Some("quality-sharpen") => Some(LayerFilter::QUALITY_SHARPENING),
        Some("supersample") => Some(LayerFilter::NORMAL_SUPER_SAMPLING),
        Some("quality-supersample") => Some(LayerFilter::QUALITY_SUPER_SAMPLING),
        _ => None,
    }
}

fn server_from_property() -> Option<SocketAddr> {
    let s = system_property(SERVER_PROPERTY)?;
    let s = s.as_str();
    s.parse::<SocketAddr>()
        .ok()
        .or_else(|| s.parse::<std::net::IpAddr>().ok().map(|ip| SocketAddr::new(ip, openlink_protocol::SERVER_PORT)))
}

/// Logged every few seconds: what reached the screen, and what the network lost.
struct Stats {
    since: std::time::Instant,
    displayed: u32,
    new_pictures: u32,
    /// Per new picture: degrees and millimetres between the pose it was rendered for and the
    /// head pose when it is displayed (what reprojection has to make up).
    errors: Vec<(f32, f32)>,
    /// Per new picture with the head turning: how far ahead (ms, + = too far) of the actual
    /// head pose the render pose was, along the motion.
    lead_ms: Vec<f32>,
    /// The same for the head's position, per new picture with the head moving.
    move_lead_ms: Vec<f32>,
    /// Per new picture that could be matched to its head sample: that sample's age.
    head_age_ms: Vec<f32>,
    /// Per shown picture: ms between decode finishing and the render loop picking it up.
    slack_ms: Vec<f32>,
    /// The last correction of SteamVR's phase.
    phase: Option<Correction>,
    /// Display frame period (ms).
    period_ms: f32,
    /// Per new picture: how many SteamVR vsyncs its stamp is after the last shown picture's,
    /// and how many display frames after it it was shown. (1, 1) is smooth; (2, 2) is a frame
    /// SteamVR never sent; (1, 2) a picture that came late; (2, 1) one skipped on the headset.
    cadence: std::collections::BTreeMap<(u32, u32), u32>,
    /// Kept across periods: the last shown picture's stamp, and display frames since.
    last_present_ns: i64,
    frames_since_new: u32,
}

impl Stats {
    fn cadence(&mut self, present_ns: i64) {
        let period_ns = (self.period_ms * 1e6) as i64;
        if self.last_present_ns != 0 && period_ns > 0 {
            let steps = ((present_ns - self.last_present_ns + period_ns / 2) / period_ns).clamp(0, 9) as u32;
            *self.cadence.entry((steps, self.frames_since_new.min(9))).or_default() += 1;
        }
        self.last_present_ns = present_ns;
        self.frames_since_new = 0;
    }
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            since: std::time::Instant::now(),
            displayed: 0,
            new_pictures: 0,
            errors: Vec::new(),
            lead_ms: Vec::new(),
            move_lead_ms: Vec::new(),
            head_age_ms: Vec::new(),
            slack_ms: Vec::new(),
            phase: None,
            period_ms: 11.1,
            cadence: Default::default(),
            last_present_ns: 0,
            frames_since_new: 0,
        }
    }
}

impl Stats {
    fn pose_error(&mut self, rendered: &Pose, actual: &xr::Posef, velocity: &xr::SpaceVelocity) {
        let a = Quat::from_array(rendered.orientation);
        let o = actual.orientation;
        let b = Quat::from_xyzw(o.x, o.y, o.z, o.w);
        let degrees = a.angle_between(b).to_degrees();
        // World-frame rotation from the actual pose to the rendered one, as a rotation vector.
        let (axis, angle) = (a * b.inverse()).normalize().to_axis_angle();
        let angle = if angle > std::f32::consts::PI { angle - std::f32::consts::TAU } else { angle };
        let vec3 = |v: xr::Vector3f| Vec3::new(v.x, v.y, v.z);
        let w = vec3(velocity.angular_velocity);
        if w.length() > 30f32.to_radians() {
            self.lead_ms.push((axis * angle).dot(w) / w.length_squared() * 1e3);
        }
        let ahead = Vec3::from_array(rendered.position) - vec3(actual.position);
        let v = vec3(velocity.linear_velocity);
        if v.length() > 0.2 {
            self.move_lead_ms.push(ahead.dot(v) / v.length_squared() * 1e3);
        }
        self.errors.push((degrees, ahead.length() * 1e3));
    }

    /// Logs every few seconds.
    fn report(&mut self, client: Option<&Connected>) {
        let elapsed = self.since.elapsed().as_secs_f32();
        if elapsed < 5.0 {
            return;
        }
        let out = client.map(|c| c.output.take_counters()).unwrap_or_default();
        if out.skipped + out.unmatched > 0 || out.released != out.collected {
            log::info!(
                "pictures dropped: {} overtaken by a newer one, {} without frame info, {} replaced before collection ({} decoded, {} collected)",
                out.skipped,
                out.unmatched,
                out.released.saturating_sub(out.collected),
                out.released,
                out.collected
            );
        }
        if out.waited > 0 {
            log::info!("late pictures: waited for {}, {} came in time", out.waited, out.caught);
        }
        if let Some(c) = self.phase.take() {
            let ms = |ns: i64| ns as f32 * 1e-6;
            log::info!(
                "picture phase: arrive {:.1} ms before pickup (target {:.1}); shifting vsync by {:.1} ms",
                ms(c.early_ns),
                ms(c.margin_ns),
                ms(c.shift_ns)
            );
        }
        if !self.errors.is_empty() {
            let pct = |v: &mut Vec<f32>, q: f32| {
                v.sort_by(f32::total_cmp);
                v[((v.len() - 1) as f32 * q) as usize]
            };
            let mut deg: Vec<f32> = self.errors.iter().map(|e| e.0).collect();
            let mut mm: Vec<f32> = self.errors.iter().map(|e| e.1).collect();
            log::info!(
                "render pose vs head at display: {:.2} deg median, {:.2} p95, {:.2} max; {:.1} mm median, {:.1} p95",
                pct(&mut deg, 0.5),
                pct(&mut deg, 0.95),
                pct(&mut deg, 1.0),
                pct(&mut mm, 0.5),
                pct(&mut mm, 0.95)
            );
        }
        if self.slack_ms.len() >= 20 {
            let mut v = std::mem::take(&mut self.slack_ms);
            v.sort_by(f32::total_cmp);
            let q = |f: f32| v[((v.len() - 1) as f32 * f) as usize];
            log::info!(
                "picture slack (decoded -> picked up): p5 {:.1} ms, p25 {:.1}, median {:.1}, p75 {:.1}, p95 {:.1}",
                q(0.05),
                q(0.25),
                q(0.5),
                q(0.75),
                q(0.95)
            );
        }
        // How the prediction went (+ = too far). Turning is meant to come 8 ms short.
        for (what, lead) in [("turning", &mut self.lead_ms), ("moving", &mut self.move_lead_ms)] {
            if lead.len() >= 20 {
                lead.sort_by(f32::total_cmp);
                log::info!(
                    "head prediction lead over {} {what} frames: {:.1} ms median (p10 {:.1}, p90 {:.1}); + = predicts too far",
                    lead.len(),
                    lead[lead.len() / 2],
                    lead[lead.len() / 10],
                    lead[lead.len() * 9 / 10]
                );
            }
        }
        if !self.head_age_ms.is_empty() {
            let v = &mut self.head_age_ms;
            v.sort_by(f32::total_cmp);
            log::info!(
                "head samples seen after {:.1} ms median (p10 {:.1}, p90 {:.1}, {} pictures); predicting {:.1} ms",
                v[v.len() / 2],
                v[v.len() / 10],
                v[v.len() * 9 / 10],
                v.len(),
                crate::tracking::HEAD_TIMING.lock().unwrap().age_ns() as f32 * 1e-6
            );
        }
        if let Some(c) = client {
            let c = c.state.lock().unwrap();
            log::info!(
                "display {:.1} fps, new pictures {:.1} fps; video total {} frames, {} lost, {} dropped waiting for IDR, {} decoder overflow",
                self.displayed as f32 / elapsed,
                self.new_pictures as f32 / elapsed,
                c.video.frames,
                c.video.lost_frames,
                c.video.dropped_frames,
                c.video_overflow
            );
        }
        let irregular: Vec<String> =
            self.cadence.iter().filter(|(k, _)| **k != (1, 1)).map(|((s, f), n)| format!("{s}v/{f}f x{n}")).collect();
        log::info!(
            "cadence: {} smooth, other (SteamVR vsyncs / display frames since the last picture): {}",
            self.cadence.get(&(1, 1)).copied().unwrap_or(0),
            if irregular.is_empty() { "none".to_string() } else { irregular.join(", ") }
        );
        let (period_ms, last_present_ns, frames_since_new) = (self.period_ms, self.last_present_ns, self.frames_since_new);
        *self = Self { period_ms, last_present_ns, frames_since_new, ..Self::default() };
    }
}
