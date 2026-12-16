//! OpenXR-backed [`TrackingSource`]: head and controllers sampled **at** the given time (no
//! prediction), plus controller input and haptics.

use openlink_client::TrackingSource;
use crate::launcher::LauncherRef;
use crate::play_space::{self, PlayOrigin};
use openlink_protocol::{
    buttons, Batteries, ControllerInput, ControllerModel, ControllerState, HapticPulse, HeadsetInfo, Motion, MotionFlags,
    PlayArea, Pose, TrackingSample,
};
use openxr as xr;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HANDS: [&str; 2] = ["/user/hand/left", "/user/hand/right"];

/// Debug: the last compressed input state per hand, to log only changes.
static LAST_INPUT: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
/// Debug: the last `grip.is_active` per hand (`u32::MAX` = never logged).
static LAST_ACTIVE: [AtomicU32; 2] = [AtomicU32::new(u32::MAX), AtomicU32::new(u32::MAX)];

/// How far ahead (microseconds) the head is sampled: SteamVR does not predict the head (the
/// driver hands it over without velocity), so the headset's runtime predicts it to when the
/// frame rendered from it will be on screen. Tuned continuously by the render loop from the
/// measured prediction lead.
pub static HEAD_HORIZON_US: AtomicI32 = AtomicI32::new(40_000);

/// The action set; created before the session's action sets are attached.
pub struct Actions {
    pub set: xr::ActionSet,
    grip: xr::Action<xr::Posef>,
    ax_click: xr::Action<bool>,
    ax_touch: xr::Action<bool>,
    by_click: xr::Action<bool>,
    by_touch: xr::Action<bool>,
    menu_click: xr::Action<bool>,
    stick_click: xr::Action<bool>,
    stick_touch: xr::Action<bool>,
    thumbrest_touch: xr::Action<bool>,
    trigger_touch: xr::Action<bool>,
    trigger: xr::Action<f32>,
    squeeze: xr::Action<f32>,
    stick: xr::Action<xr::Vector2f>,
    haptic: xr::Action<xr::Haptic>,
    hands: [xr::Path; 2],
}

impl Actions {
    pub fn new(instance: &xr::Instance) -> xr::Result<Self> {
        let set = instance.create_action_set("openlink", "OpenLink", 0)?;
        let hands = [instance.string_to_path(HANDS[0])?, instance.string_to_path(HANDS[1])?];
        macro_rules! action {
            ($name:literal, $label:literal) => {
                set.create_action($name, $label, &hands)?
            };
        }
        let a = Self {
            grip: action!("grip_pose", "Grip pose"),
            ax_click: action!("ax_click", "A/X"),
            ax_touch: action!("ax_touch", "A/X touch"),
            by_click: action!("by_click", "B/Y"),
            by_touch: action!("by_touch", "B/Y touch"),
            menu_click: action!("menu_click", "Menu"),
            stick_click: action!("stick_click", "Thumbstick click"),
            stick_touch: action!("stick_touch", "Thumbstick touch"),
            thumbrest_touch: action!("thumbrest_touch", "Thumbrest touch"),
            trigger_touch: action!("trigger_touch", "Trigger touch"),
            trigger: action!("trigger", "Trigger"),
            squeeze: action!("squeeze", "Grip"),
            stick: action!("stick", "Thumbstick"),
            haptic: action!("haptic", "Haptics"),
            set,
            hands,
        };
        let p = |s: &str| instance.string_to_path(s);
        let mut b = Vec::new();
        for (i, hand) in HANDS.iter().enumerate() {
            let (ax, by) = if i == 0 { ("x", "y") } else { ("a", "b") };
            b.push(xr::Binding::new(&a.grip, p(&format!("{hand}/input/grip/pose"))?));
            b.push(xr::Binding::new(&a.ax_click, p(&format!("{hand}/input/{ax}/click"))?));
            b.push(xr::Binding::new(&a.ax_touch, p(&format!("{hand}/input/{ax}/touch"))?));
            b.push(xr::Binding::new(&a.by_click, p(&format!("{hand}/input/{by}/click"))?));
            b.push(xr::Binding::new(&a.by_touch, p(&format!("{hand}/input/{by}/touch"))?));
            b.push(xr::Binding::new(&a.stick_click, p(&format!("{hand}/input/thumbstick/click"))?));
            b.push(xr::Binding::new(&a.stick_touch, p(&format!("{hand}/input/thumbstick/touch"))?));
            b.push(xr::Binding::new(&a.thumbrest_touch, p(&format!("{hand}/input/thumbrest/touch"))?));
            b.push(xr::Binding::new(&a.trigger_touch, p(&format!("{hand}/input/trigger/touch"))?));
            b.push(xr::Binding::new(&a.trigger, p(&format!("{hand}/input/trigger/value"))?));
            b.push(xr::Binding::new(&a.squeeze, p(&format!("{hand}/input/squeeze/value"))?));
            b.push(xr::Binding::new(&a.stick, p(&format!("{hand}/input/thumbstick"))?));
            b.push(xr::Binding::new(&a.haptic, p(&format!("{hand}/output/haptic"))?));
        }
        // Only the left controller has a bindable menu button (the right one is the system button).
        b.push(xr::Binding::new(&a.menu_click, p("/user/hand/left/input/menu/click")?));
        instance.suggest_interaction_profile_bindings(p("/interaction_profiles/oculus/touch_controller")?, &b)?;
        // The same bindings for Touch Plus and Touch Pro (both profiles have every path above),
        // so the runtime binds the profile of the controllers actually in use and
        // `XrTracking::controllers` can tell them apart; with the plain Touch profile alone it
        // reports that one for every generation.
        let exts = instance.exts();
        for (have, profile) in [
            (exts.meta_touch_controller_plus.is_some(), "/interaction_profiles/meta/touch_controller_plus"),
            (exts.fb_touch_controller_pro.is_some(), "/interaction_profiles/facebook/touch_controller_pro"),
        ] {
            if have {
                if let Err(e) = instance.suggest_interaction_profile_bindings(p(profile)?, &b) {
                    log::warn!("cannot bind {profile}: {e}");
                }
            }
        }
        Ok(a)
    }
}

impl Actions {
    pub fn grip_space<G: xr::Graphics>(&self, session: &xr::Session<G>, hand: usize) -> xr::Result<xr::Space> {
        self.grip.create_space(session, self.hands[hand], xr::Posef::IDENTITY)
    }
}

pub struct XrTracking {
    pub instance: xr::Instance,
    pub session: xr::Session<xr::AnyGraphics>,
    pub actions: Actions,
    /// Where everything is located: the boundary's floor at the last recentre (`play_space`),
    /// rebuilt from `origin` whenever the render loop moves it.
    pub play: xr::Space,
    pub origin: Arc<PlayOrigin>,
    /// `origin`'s generation `play` was built from.
    pub play_generation: u64,
    /// The boundary in `play`, and when it was read (re-read every second: the user can redraw
    /// the boundary without a recentre).
    pub play_area: Option<(Instant, Option<PlayArea>)>,
    pub view: xr::Space,
    pub grips: [xr::Space; 2],
    pub info: HeadsetInfo,
    /// The last head motion with a valid pose, repeated (without velocity) when OpenXR cannot
    /// locate the head, so no identity pose is ever sent.
    pub last_hmd: Option<Motion>,
    /// Head samples OpenXR could not locate since the last log, and when that was.
    pub lost_hmd: (u32, Option<std::time::Instant>),
    /// For reading the headset battery through JNI.
    pub app: android_activity::AndroidApp,
    /// The launcher menu, shared with the render loop and the client thread.
    pub launcher: LauncherRef,
}

impl XrTracking {
    /// `CLOCK_MONOTONIC` nanoseconds -> `XrTime`.
    fn xr_time(&self, ns: i64) -> xr::Time {
        let ts = libc::timespec { tv_sec: ns / 1_000_000_000, tv_nsec: ns % 1_000_000_000 };
        let mut out = xr::Time::from_nanos(ns);
        if let Some(ext) = self.instance.exts().khr_convert_timespec_time {
            // SAFETY: valid instance and pointers.
            unsafe { (ext.convert_timespec_time_to_time)(self.instance.as_raw(), &ts, &mut out) };
        }
        out
    }

    fn controller(&self, hand: usize, t: xr::Time) -> Option<ControllerState> {
        let s = &self.session;
        let path = self.actions.hands[hand];
        let a = &self.actions;
        let active = a.grip.is_active(s, path).unwrap_or(false);
        let was_active = LAST_ACTIVE[hand].swap(active as u32, Ordering::Relaxed);
        if was_active != active as u32 {
            log::info!("controller {hand}: active={active}");
        }
        if !active {
            return None;
        }
        let motion = relate(&self.grips[hand], &self.play, t);
        let b = |action: &xr::Action<bool>, bit: u32| {
            if action.state(s, path).map(|st| st.current_state).unwrap_or(false) {
                bit
            } else {
                0
            }
        };
        let f = |action: &xr::Action<f32>| action.state(s, path).map(|st| st.current_state).unwrap_or(0.0);
        let stick = a.stick.state(s, path).map(|st| st.current_state).unwrap_or_default();
        let grip = f(&a.squeeze);
        let input = ControllerInput {
            buttons: b(&a.ax_click, buttons::A_X_CLICK)
                | b(&a.ax_touch, buttons::A_X_TOUCH)
                | b(&a.by_click, buttons::B_Y_CLICK)
                | b(&a.by_touch, buttons::B_Y_TOUCH)
                | b(&a.menu_click, buttons::MENU_CLICK)
                | b(&a.stick_click, buttons::THUMBSTICK_CLICK)
                | b(&a.stick_touch, buttons::THUMBSTICK_TOUCH)
                | b(&a.thumbrest_touch, buttons::THUMBREST_TOUCH)
                | b(&a.trigger_touch, buttons::TRIGGER_TOUCH)
                // Touch has no grip sensor; any pressure counts as touching.
                | if grip > 0.05 { buttons::GRIP_TOUCH } else { 0 },
            trigger: f(&a.trigger),
            grip,
            thumbstick: [stick.x, stick.y],
        };
        // Debug: one line per change of buttons, trigger half-press, grip half-press or stick.
        let flags = input.buttons
            | if input.trigger > 0.5 { 1 << 31 } else { 0 }
            | if input.grip > 0.5 { 1 << 30 } else { 0 }
            | if input.thumbstick != [0.0, 0.0] { 1 << 29 } else { 0 };
        let previous = LAST_INPUT[hand].swap(flags, Ordering::Relaxed);
        if flags != previous {
            log::info!(
                "controller {hand}: buttons {:#x}, trigger {:.2}, grip {:.2}, stick {:?}",
                input.buttons,
                input.trigger,
                input.grip,
                input.thumbstick
            );
        }
        Some(ControllerState { motion, input })
    }

    /// Reads the launcher's controls: left menu toggles it, right stick moves the selection and
    /// the right trigger launches it. The render loop turns these edges into a selection.
    fn poll_launcher(&mut self) {
        let s = &self.session;
        let a = &self.actions;
        let menu = a.menu_click.state(s, a.hands[0]).map(|st| st.current_state).unwrap_or(false);
        let trigger = a.trigger.state(s, a.hands[1]).map(|st| st.current_state).unwrap_or(0.0) > 0.5;
        let stick = a.stick.state(s, a.hands[1]).map(|st| st.current_state).unwrap_or_default();
        let mut l = self.launcher.lock().unwrap();
        if menu && !l.menu_down {
            let now = std::time::Instant::now();
            match l.last_menu {
                Some(t) if now.duration_since(t) <= std::time::Duration::from_millis(350) => {
                    l.open = !l.open;
                    l.last_menu = None;
                    log::info!("launcher: double menu click, open={}", l.open);
                }
                _ => {
                    l.last_menu = Some(now);
                    log::info!("launcher: single menu click");
                }
            }
        }
        l.menu_down = menu;
        let dir = if stick.y < -0.5 {
            1
        } else if stick.y > 0.5 {
            -1
        } else {
            0
        };
        if l.open {
            if dir != 0 && l.stick_dir == 0 {
                l.navigate += dir;
            }
            if trigger && !l.trigger_down {
                l.activate = true;
            }
        }
        l.stick_dir = dir;
        l.trigger_down = trigger;
    }
}

impl XrTracking {
    /// Rebuilds the play space when the render loop has moved its origin (a recentre).
    fn follow_origin(&mut self) {
        let (generation, origin) = self.origin.get();
        if generation == self.play_generation {
            return;
        }
        match play_space::create(&self.session, origin) {
            Ok(space) => {
                self.play = space;
                self.play_generation = generation;
                // The boundary moved with it; the next status read sends it at once.
                self.play_area = None;
                // The last head pose is in the old space.
                self.last_hmd = None;
            }
            Err(err) => log::warn!("cannot rebuild the play space: {err}"),
        }
    }
}

fn relate(space: &xr::Space, base: &xr::Space, t: xr::Time) -> Motion {
    let Ok((loc, vel)) = space.relate(base, t) else {
        return Motion { pose: Pose::IDENTITY, linear_velocity: [0.0; 3], angular_velocity: [0.0; 3], flags: MotionFlags(0) };
    };
    let lf = loc.location_flags;
    let vf = vel.velocity_flags;
    let mut flags = 0;
    for (have, bit) in [
        (lf.contains(xr::SpaceLocationFlags::POSITION_VALID), MotionFlags::POSITION_VALID),
        (lf.contains(xr::SpaceLocationFlags::ORIENTATION_VALID), MotionFlags::ORIENTATION_VALID),
        (lf.contains(xr::SpaceLocationFlags::POSITION_TRACKED), MotionFlags::POSITION_TRACKED),
        (lf.contains(xr::SpaceLocationFlags::ORIENTATION_TRACKED), MotionFlags::ORIENTATION_TRACKED),
        (vf.contains(xr::SpaceVelocityFlags::LINEAR_VALID), MotionFlags::LINEAR_VELOCITY_VALID),
        (vf.contains(xr::SpaceVelocityFlags::ANGULAR_VALID), MotionFlags::ANGULAR_VELOCITY_VALID),
    ] {
        if have {
            flags |= bit;
        }
    }
    let (p, o) = (loc.pose.position, loc.pose.orientation);
    let (v, w) = (vel.linear_velocity, vel.angular_velocity);
    Motion {
        pose: Pose { position: [p.x, p.y, p.z], orientation: [o.x, o.y, o.z, o.w] },
        linear_velocity: [v.x, v.y, v.z],
        angular_velocity: [w.x, w.y, w.z],
        flags: MotionFlags(flags),
    }
}

impl TrackingSource for XrTracking {
    fn info(&self) -> HeadsetInfo {
        self.info.clone()
    }

    fn take_launch(&mut self) -> Option<u32> {
        self.launcher.lock().unwrap().pending_launch.take()
    }

    fn sample(&mut self, time_ns: i64) -> TrackingSample {
        self.follow_origin();
        let t = self.xr_time(time_ns);
        // Fails harmlessly (not focused) while the app is in the background.
        let _ = self.session.sync_actions(&[xr::ActiveActionSet::new(&self.actions.set)]);
        self.poll_launcher();
        let horizon_ns = HEAD_HORIZON_US.load(Ordering::Relaxed) as i64 * 1000;
        // Orientation is predicted the whole way; the display's reprojection absorbs what is
        // left. Position only a little: extrapolated head translation turns every small
        // movement into swimming parallax, which reprojection cannot undo.
        let mut hmd = relate(&self.view, &self.play, self.xr_time(time_ns + horizon_ns));
        let near = relate(&self.view, &self.play, self.xr_time(time_ns + horizon_ns / 4));
        if near.flags.is_valid() {
            hmd.pose.position = near.pose.position;
        }
        if hmd.flags.is_valid() {
            self.last_hmd = Some(hmd);
        } else if let Some(last) = self.last_hmd {
            self.lost_hmd.0 += 1;
            let (count, since) = &mut self.lost_hmd;
            if since.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
                log::warn!("head not locatable for {count} samples; repeating the last good pose");
                (*count, *since) = (0, Some(std::time::Instant::now()));
            }
            hmd = Motion { linear_velocity: [0.0; 3], angular_velocity: [0.0; 3], ..last };
            hmd.flags.0 &= !(MotionFlags::LINEAR_VELOCITY_VALID | MotionFlags::ANGULAR_VELOCITY_VALID);
        }
        TrackingSample {
            sample_time_ns: time_ns,
            hmd,
            controllers: [self.controller(0, t), self.controller(1, t)],
        }
    }

    fn play_area(&mut self) -> Option<PlayArea> {
        if let Some((read, area)) = self.play_area {
            if read.elapsed() < Duration::from_secs(1) {
                return area;
            }
        }
        let bounds = self.session.reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE).ok().flatten();
        let area = bounds.filter(|b| b.width > 0.0 && b.height > 0.0).map(|b| play_space::play_area(b, self.origin.get().1));
        self.play_area = Some((Instant::now(), area));
        area
    }

    fn controllers(&mut self) -> Option<[Option<ControllerModel>; 2]> {
        Some([0, 1].map(|hand| {
            let profile = self.session.current_interaction_profile(self.actions.hands[hand]).ok()?;
            if profile == xr::Path::NULL {
                return None;
            }
            let name = self.instance.path_to_string(profile).ok()?;
            ControllerModel::from_interaction_profile(&name, &self.info.model)
        }))
    }

    fn battery(&mut self) -> Option<Batteries> {
        let controllers =
            [0, 1].map(|hand| crate::battery::controller(&self.instance, &self.session, self.actions.hands[hand]));
        Some(Batteries { hmd: crate::battery::headset(&self.app), controllers })
    }

    fn haptics(&mut self, p: HapticPulse) {
        let vibration = xr::HapticVibration::new()
            .amplitude(p.amplitude.clamp(0.0, 1.0))
            .frequency(p.frequency_hz)
            .duration(xr::Duration::from_nanos(Duration::from_secs_f32(p.duration_s.max(0.0)).as_nanos() as i64));
        let _ = self.actions.haptic.apply_feedback(&self.session, self.actions.hands[p.hand as usize], &vibration);
    }
}
