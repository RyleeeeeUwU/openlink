//! How SteamVR should carry a controller's motion on: the way Meta's Link does.
//!
//! SteamVR carries a pose on in a straight line, with the velocities it was given, to the moment
//! a game asks for. Link's runtime does the same. In 14 minutes of Beat Saber recorded over Link
//! (Quest 3, 90 Hz, an OpenXR API layer asking the runtime for 0-80 ms ahead all the while), every
//! answer was the newest measurement, `q * exp(w t)` and `p + v t`, to within rounding, however
//! fast the hand and however far ahead. Nothing is shortened, damped or bent. What there is to
//! copy is two numbers:
//!
//! - **How long.** The poses Beat Saber moves its sabers by are carried on for 59 ms from the
//!   measurement (p10 57.6, p90 61.2): [`LINK_CARRIES_S`].
//! - **Which point goes straight.** While the controller turns, only one point of it can. Link's
//!   is not SteamVR's origin but one 5 cm away from it ([`straight_point`]).
//!
//! The measurements themselves are as good as Link's: the velocities belong to a moment 5 ms
//! before the one the headset app asks for ([`MEASURED_BEFORE_S`]), and at that moment neither
//! they nor Link's lag behind the hand's path.
//!
//! Everything cleverer that was tried here felt wrong on a headset: accelerations for position and
//! rotation apart made the centre of rotation flop about, a rigid body moved along its arc was
//! floaty and shaky, a line that got shorter with speed and braking drew full swings small and
//! late, and one that got longer while speeding up was "insanely wild". The first version, a
//! straight line for SteamVR's time and 60% of the photon latency, had "perfect form" and went a
//! little too far with a long photon latency. Link's time does not grow with OpenLink's latency.

use crate::{controller_raw_from_grip, ControllerModel, DriverPoseState};
use glam::DVec3;
use openlink_protocol::Hand;

/// Frame periods from a sample to the moment a game has SteamVR predict it to. Unity asks for the
/// poses a game moves its objects by at the start of its update, 31 ms ahead at 90 Hz; the newest
/// sample is another 1.5 ms old. It asks again just before drawing, a frame less ahead, over Link
/// too: a game that uses those gets a line that much shorter on both.
const GAME_FRAMES: f64 = 2.93;
/// How long Link carries a measurement on for, for those same poses.
const LINK_CARRIES_S: f64 = 0.0593;
/// How long before a sample's time its velocities were measured. The headset's runtime has
/// already carried the pose on for this long, in the same straight line. 5-5.5 ms in 10 minutes of
/// play over OpenLink. With 6 ms here and 3 frames above, the line came out at 57.5 ms, not 59.3.
const MEASURED_BEFORE_S: f64 = 0.005;
/// The point that Link moves in a straight line, in the frame of the grip pose (metres). The same
/// for both hands.
const STRAIGHT_POINT_IN_GRIP: DVec3 = DVec3::new(0.0, -0.0196, -0.0460);
/// Time constant for following a new photon latency. It has been seen to jump by a vsync every
/// few seconds, which would move a slowly moving controller back and forth.
const LATENCY_FOLLOW_S: f64 = 2.0;
/// A sample this much older than the last one is from another timeline.
const CLOCK_STEP_NS: i64 = 10_000_000;

/// The point to move in a straight line, in the controller's raw frame.
pub fn straight_point(model: ControllerModel, hand: Hand) -> DVec3 {
    let raw = controller_raw_from_grip(model, hand);
    raw.rotation.inverse() * (STRAIGHT_POINT_IN_GRIP - raw.translation)
}

/// `state` as seen from `point` of the device: where that is and how it moves.
pub fn seen_from(state: &DriverPoseState, point: DVec3) -> DriverPoseState {
    let arm = state.rotation * point;
    let turning = state.rotation * state.angular_velocity;
    DriverPoseState { position: state.position + arm, velocity: state.velocity + turning.cross(arm), ..*state }
}

/// Decides how old to call one controller's samples.
#[derive(Debug, Default)]
pub struct SwingPredictor {
    /// The photon latency in use and the sample it was last moved at.
    latency: Option<(i64, f64)>,
}

impl SwingPredictor {
    /// Forgets the latency followed so far (the controller was lost or put down).
    pub fn reset(&mut self) {
        self.latency = None;
    }

    /// `state`, sampled at `sample_ns`, with the age that has SteamVR carry it as far as Link
    /// would. `frame_s` is the display's frame period and `photons_s` the time from the vsync a
    /// frame is made for to its photons. The pose and velocities stay the measured ones, so games
    /// that throw things with them are told the truth.
    pub fn predict(&mut self, state: &DriverPoseState, sample_ns: i64, frame_s: f64, photons_s: f64) -> DriverPoseState {
        let steamvr_s = GAME_FRAMES * frame_s;
        // Never past the photons: at high frame rates they can be nearer than Link's were, and
        // the saber would run ahead of the hand.
        let to_photons = steamvr_s + self.follow(sample_ns, photons_s);
        let reach = (LINK_CARRIES_S - MEASURED_BEFORE_S).min(to_photons);
        DriverPoseState { time_offset_s: state.time_offset_s + steamvr_s - reach, ..*state }
    }

    /// Moves the photon latency in use towards `measured`.
    fn follow(&mut self, now: i64, measured: f64) -> f64 {
        let used = match self.latency {
            Some((last, used)) if now > last - CLOCK_STEP_NS => {
                let dt = (now - last).max(0) as f64 * 1e-9;
                used + (measured - used) * (1.0 - (-dt / LATENCY_FOLLOW_S).exp())
            }
            // The first one, or the clock stepped back (a new session).
            _ => measured,
        };
        self.latency = Some((now, used));
        used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::DQuat;

    const STEP_NS: i64 = 2_000_000;
    /// A Quest 3 at 90 Hz.
    const FRAME_S: f64 = 1.0 / 90.0;
    const PHOTONS_S: f64 = 0.030;

    fn state() -> DriverPoseState {
        DriverPoseState {
            position: DVec3::new(0.3, 1.1, -0.4),
            rotation: DQuat::from_euler(glam::EulerRot::XYZ, 0.4, -1.1, 0.7),
            velocity: DVec3::new(1.5, -2.0, 0.6),
            angular_velocity: DVec3::new(20.0, -6.0, 3.0),
            time_offset_s: -0.003,
            valid: true,
            tracked: true,
        }
    }

    /// How long after its sample SteamVR carries `out` for a game, given what it was made from.
    fn carried(from: &DriverPoseState, out: &DriverPoseState, frame_s: f64) -> f64 {
        GAME_FRAMES * frame_s + from.time_offset_s - out.time_offset_s
    }

    #[test]
    fn a_motion_is_carried_on_as_long_as_by_link_whatever_its_speed() {
        for speed in [0.0, 0.1, 1.0, 3.0] {
            for photons in [0.025, 0.030, 0.045] {
                let mut s = state();
                s.velocity *= speed;
                s.angular_velocity *= speed;
                let out = SwingPredictor::default().predict(&s, 0, FRAME_S, photons);
                assert!((carried(&s, &out, FRAME_S) + MEASURED_BEFORE_S - LINK_CARRIES_S).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn never_past_the_photons() {
        let (frame_s, photons_s) = (1.0 / 165.0, 0.024);
        let out = SwingPredictor::default().predict(&state(), 0, frame_s, photons_s);
        assert!((carried(&state(), &out, frame_s) - (GAME_FRAMES * frame_s + photons_s)).abs() < 1e-12);
    }

    #[test]
    fn only_the_age_of_a_sample_changes() {
        let s = state();
        let out = SwingPredictor::default().predict(&s, 0, FRAME_S, PHOTONS_S);
        assert_eq!(DriverPoseState { time_offset_s: s.time_offset_s, ..out }, s);
    }

    #[test]
    fn the_straight_point_is_where_link_has_it() {
        for hand in [Hand::Left, Hand::Right] {
            let point = straight_point(ControllerModel::QuestPlus, hand);
            let raw = controller_raw_from_grip(ControllerModel::QuestPlus, hand);
            assert!((raw.translation + raw.rotation * point - STRAIGHT_POINT_IN_GRIP).length() < 1e-12);
            // Seen from there and from the origin, it is the same motion of the same body.
            let s = state();
            let from = seen_from(&s, point);
            let dt = 1e-6;
            let turned = s.rotation * DQuat::from_scaled_axis(s.angular_velocity * dt);
            let moved = from.position + from.velocity * dt - turned * point;
            assert!((moved - (s.position + s.velocity * dt)).length() < 1e-9);
            let back = seen_from(&from, -point);
            assert!((back.position - s.position).length() < 1e-12 && (back.velocity - s.velocity).length() < 1e-9);
        }
    }

    #[test]
    fn a_new_latency_is_followed_slowly() {
        let frame_s = 1.0 / 165.0;
        let mut p = SwingPredictor::default();
        let s = state();
        let reach = |p: &mut SwingPredictor, i: i64, h: f64| carried(&s, &p.predict(&s, i * STEP_NS, frame_s, h), frame_s);
        let want = |h: f64| GAME_FRAMES * frame_s + h;
        assert!((reach(&mut p, 0, 0.022) - want(0.022)).abs() < 1e-12);
        assert!(reach(&mut p, 1, 0.030) < want(0.0221));
        let mut last = 0.0;
        for i in 2..8000 {
            last = reach(&mut p, i, 0.030);
        }
        assert!((last - want(0.030)).abs() < 1e-4);
    }

    #[test]
    fn a_clock_step_or_reset_forgets_the_latency() {
        let mut p = SwingPredictor::default();
        p.predict(&state(), 1_000_000_000, FRAME_S, 0.030);
        p.predict(&state(), 0, FRAME_S, 0.040);
        assert_eq!(p.latency, Some((0, 0.040)));
        p.reset();
        assert!(p.latency.is_none());
    }
}
