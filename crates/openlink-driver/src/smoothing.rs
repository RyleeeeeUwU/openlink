//! SteamVR's motion smoothing, the driver's half: when to run the game at half rate.
//!
//! With a driver in direct mode SteamVR only passes on what the user chose (flags handed to
//! `GetFrameTiming`); pacing the game and making the frames in between are the driver's to do.
//! The frames are made by the server, on the GPU that has them (`video/motion.rs` there). Here
//! is decided when the game is throttled (a game that misses frames now and then delivers them
//! at uneven times, which no synthesis hides, where one held to every other vsync is even) and
//! which vsyncs need a frame made for them.
//!
//! Both are the driver's own work (`direct_mode.rs`). Measured with SteamVR 2.19.7 and a test
//! application: the throttle count reported in `GetFrameTiming` is only recorded (a 5 ms game
//! went on at 90 fps), but SteamVR gives the game its next poses once `PostPresent` returns, so
//! holding that holds the game. And the compositor presents once per game frame: a vsync the
//! game misses brings no repeat of the last frame, but nothing at all (63 presents/s for a
//! 15 ms game).

use crate::ovr::{
    VRCompositor_ReprojectionMotion_AppThrottled, VRCompositor_ReprojectionMotion_Enabled,
    VRCompositor_ReprojectionMotion_ForcedOn,
};
use std::time::{Duration, Instant};

/// Presents looked at to tell whether the game keeps up, and how many of them may repeat a
/// picture before it does not. A few repeats are hitches: synthesized, but not worth half rate.
const WINDOW: u32 = 45;
const MAX_REPEATS: u32 = 9;
/// The game gets its full rate back once its frames take less than this much of a vsync
/// interval, for as long as [`Smoothing::hold`].
const FITS: f32 = 0.8;
const MIN_HOLD: Duration = Duration::from_secs(1);
const MAX_HOLD: Duration = Duration::from_secs(16);
/// Going back to half rate this soon means full rate was a mistake: wait longer next time.
const TOO_SOON: Duration = Duration::from_secs(5);
/// Frame times older than this say nothing about the game now.
const COST_AGE: Duration = Duration::from_secs(2);
/// From this much of a vsync interval on, a held game starts its frames two vsyncs ahead rather
/// than one: short of 1, as a frame that just misses its vsync is shown two later.
const OVERRUNS: f32 = 0.85;
/// Past this long without a new frame the game is loading or hung. Nothing is made up for it:
/// the headset reprojects the last frame, as without motion smoothing.
const MAX_GAP_NS: i64 = 100_000_000;
/// Without frame times from SteamVR, full rate is simply tried again after this long.
const BLIND_RETRY: Duration = Duration::from_secs(10);

pub struct Smoothing {
    /// SteamVR's `VRCompositor_ReprojectionMotion_*` flags for the running application.
    flags: u32,
    /// A game is showing, not SteamVR's own scene.
    game: bool,
    /// The game is held at half rate because it did not keep up.
    halved: bool,
    presents: u32,
    repeats: u32,
    /// The game's frame time as a fraction of the vsync interval, and when it was measured.
    cost: Option<(f32, Instant)>,
    /// Since when the game's frames would fit a vsync interval again.
    fits_since: Option<Instant>,
    halved_since: Option<Instant>,
    restored: Option<Instant>,
    hold: Duration,
}

impl Smoothing {
    pub const fn new() -> Self {
        Self {
            flags: 0,
            game: false,
            halved: false,
            presents: 0,
            repeats: 0,
            cost: None,
            fits_since: None,
            halved_since: None,
            restored: None,
            hold: MIN_HOLD,
        }
    }

    /// The flags SteamVR passed to `GetFrameTiming`. Returns whether they changed.
    pub fn set_flags(&mut self, flags: u32) -> bool {
        let flags = flags
            & (VRCompositor_ReprojectionMotion_Enabled
                | VRCompositor_ReprojectionMotion_ForcedOn
                | VRCompositor_ReprojectionMotion_AppThrottled);
        let changed = flags != self.flags;
        self.flags = flags;
        if !self.enabled() {
            self.reset();
        }
        changed
    }

    /// Whether missing frames are to be synthesized.
    pub fn enabled(&self) -> bool {
        self.flags & (VRCompositor_ReprojectionMotion_Enabled | VRCompositor_ReprojectionMotion_ForcedOn) != 0
    }

    /// Whether the game runs at half rate for motion smoothing. (`AppThrottled`, a game that
    /// asked for interleaved reprojection itself, also comes with motion smoothing off; it then
    /// changes nothing, as before.)
    pub fn halves(&self) -> bool {
        self.enabled()
            && self.game
            && (self.halved
                || self.flags & (VRCompositor_ReprojectionMotion_ForcedOn | VRCompositor_ReprojectionMotion_AppThrottled) != 0)
    }

    /// Whether the game's frames take longer than a vsync interval, so that they are shown a
    /// vsync later than at full rate and their poses must be predicted that much further.
    pub fn overruns(&self) -> bool {
        self.halves() && self.cost.map_or(self.halved, |(c, _)| c > OVERRUNS)
    }

    /// One vsync of a game: `repeat`, without a new picture from it.
    /// Returns whether the game goes to half rate or back.
    pub fn present(&mut self, repeat: bool, now: Instant) -> bool {
        if !self.enabled() {
            return false;
        }
        self.game = true;
        if self.halved {
            let held = self.halved_since.map_or(Duration::ZERO, |t| now - t);
            let blind = self.cost.is_none_or(|(_, at)| now - at > COST_AGE);
            let fits = !blind && self.fits_since.is_some_and(|t| now - t >= self.hold);
            if fits || (blind && held >= BLIND_RETRY.max(self.hold)) {
                self.halved = false;
                self.restored = Some(now);
                (self.presents, self.repeats) = (0, 0);
                return true;
            }
            return false;
        }
        self.presents += 1;
        self.repeats += repeat as u32;
        if self.repeats > MAX_REPEATS {
            self.hold = match self.restored {
                Some(t) if now - t < TOO_SOON => (self.hold * 2).min(MAX_HOLD),
                _ => MIN_HOLD,
            };
            self.halved = true;
            self.halved_since = Some(now);
            self.fits_since = None;
            (self.presents, self.repeats) = (0, 0);
            return true;
        }
        if self.presents >= WINDOW {
            (self.presents, self.repeats) = (0, 0);
        }
        false
    }

    /// The game's frame time (the longer of its CPU and GPU time) lately, as a fraction of the
    /// vsync interval.
    pub fn cost(&mut self, cost: f32, now: Instant) {
        self.cost = Some((cost, now));
        if cost >= FITS {
            self.fits_since = None;
        } else {
            self.fits_since.get_or_insert(now);
        }
    }

    /// No game is showing (SteamVR's own scene): start over with the next.
    pub fn reset(&mut self) {
        *self = Self { flags: self.flags, ..Self::new() };
    }
}

/// The vsync to make a frame for, asked at each vsync `now_ns`; all times are vsyncs, `period`
/// apart. `game`: the one the game's last frame is for. `sent`: the last one any frame is for.
/// `every`: how many vsyncs apart the game's frames are meant to be.
///
/// While the game is held back the gap is known beforehand, and is filled a whole vsync early,
/// like a frame from a game that keeps up. Otherwise a vsync can only be found missed once it
/// is here; its frame goes out late, but still before the next one's.
pub fn vsync_to_fill(now_ns: i64, period: i64, game: i64, sent: i64, every: u32) -> Option<i64> {
    let next = now_ns + period;
    // Half a period of slack: the headset's phase corrections move the vsyncs.
    let before = |a: i64, b: i64| a < b - period / 2;
    if now_ns - game > MAX_GAP_NS || !before(sent, next) {
        None
    } else if before(next, game + every as i64 * period) {
        Some(next)
    } else {
        before(sent, now_ns).then_some(now_ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VSYNC: Duration = Duration::from_micros(11_111);

    /// `secs` of presents, every `every`th one a new picture, with frame times of `cost`.
    fn run(s: &mut Smoothing, now: &mut Instant, secs: f32, every: u32, cost: Option<f32>) {
        for i in 0..(secs / VSYNC.as_secs_f32()) as u32 {
            *now += VSYNC;
            if let (Some(c), 0) = (cost, i % 22) {
                s.cost(c, *now);
            }
            s.present(i % every != 0, *now);
        }
    }

    fn enabled() -> Smoothing {
        let mut s = Smoothing::new();
        assert!(s.set_flags(VRCompositor_ReprojectionMotion_Enabled));
        s
    }

    #[test]
    fn only_acts_when_the_user_enabled_it() {
        let (mut s, mut now) = (Smoothing::new(), Instant::now());
        run(&mut s, &mut now, 2.0, 2, Some(1.5));
        assert!(!s.enabled() && !s.halves());
    }

    #[test]
    fn halves_a_game_that_misses_frames_until_it_fits_again() {
        let (mut s, mut now) = (enabled(), Instant::now());
        // An odd hitch is not a reason.
        run(&mut s, &mut now, 3.0, 1, Some(0.82));
        s.present(true, now);
        assert!(!s.halves());
        run(&mut s, &mut now, 1.0, 2, Some(1.3));
        assert!(s.halves() && s.overruns());
        // Held, its repeats are expected; frames that only just fit do not get full rate.
        run(&mut s, &mut now, 5.0, 2, Some(0.82));
        assert!(s.halves() && !s.overruns());
        // (Stops when given back: going on missing frames would halve it again.)
        let start = now;
        while s.halves() {
            run(&mut s, &mut now, 0.1, 2, Some(0.5));
            assert!(now - start < Duration::from_secs(2));
        }
    }

    #[test]
    fn waits_longer_after_giving_full_rate_back_too_soon() {
        let (mut s, mut now) = (enabled(), Instant::now());
        for _ in 0..3 {
            run(&mut s, &mut now, 0.5, 2, None);
            assert!(s.halves());
            let start = now;
            while s.halves() {
                run(&mut s, &mut now, 0.1, 2, Some(0.5));
                assert!(now - start < MAX_HOLD);
            }
        }
        assert_eq!(s.hold, MIN_HOLD * 4);
    }

    #[test]
    fn forced_on_and_the_application_itself_halve_at_once() {
        let mut s = Smoothing::new();
        s.set_flags(VRCompositor_ReprojectionMotion_ForcedOn);
        assert!(s.enabled() && !s.halves(), "no game yet");
        s.present(false, Instant::now());
        assert!(s.halves() && !s.overruns());
        s.set_flags(VRCompositor_ReprojectionMotion_Enabled | VRCompositor_ReprojectionMotion_AppThrottled);
        assert!(s.halves());
        // The application's own throttling means nothing with motion smoothing off.
        s.set_flags(VRCompositor_ReprojectionMotion_AppThrottled);
        s.present(false, Instant::now());
        assert!(!s.enabled() && !s.halves());
    }

    #[test]
    fn fills_the_vsyncs_the_game_leaves_out() {
        const P: i64 = 11_111_111;
        // At full rate: nothing while the game keeps up, a missed vsync once it is here.
        assert_eq!(vsync_to_fill(10 * P, P, 11 * P, 11 * P, 1), None);
        assert_eq!(vsync_to_fill(10 * P, P, 10 * P, 10 * P, 1), None);
        assert_eq!(vsync_to_fill(10 * P, P, 9 * P, 9 * P, 1), Some(10 * P));
        // Held at half rate: the vsync after the game's, early and only once.
        assert_eq!(vsync_to_fill(10 * P, P, 10 * P, 10 * P, 2), Some(11 * P));
        assert_eq!(vsync_to_fill(10 * P, P, 10 * P, 11 * P, 2), None);
        // The game's turn: waited for, then filled too.
        assert_eq!(vsync_to_fill(11 * P, P, 10 * P, 11 * P, 2), None);
        assert_eq!(vsync_to_fill(12 * P, P, 10 * P, 11 * P, 2), Some(12 * P));
        // Phase corrections do not matter; a game that stopped is left alone.
        assert_eq!(vsync_to_fill(10 * P + 100_000, P, 10 * P, 10 * P, 2), Some(11 * P + 100_000));
        assert_eq!(vsync_to_fill(30 * P, P, 10 * P, 10 * P, 2), None);
    }

    #[test]
    fn without_frame_times_full_rate_is_tried_again() {
        let (mut s, mut now) = (enabled(), Instant::now());
        run(&mut s, &mut now, 0.5, 2, None);
        assert!(s.halves());
        run(&mut s, &mut now, 8.0, 2, None);
        assert!(s.halves());
        let start = now;
        while s.halves() {
            run(&mut s, &mut now, 0.1, 2, None);
            assert!(now - start < BLIND_RETRY);
        }
    }
}
