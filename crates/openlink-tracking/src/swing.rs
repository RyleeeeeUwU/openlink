//! Carrying a controller's pose part of the way to the photons, as the rigid body it is.
//!
//! SteamVR extrapolates a pose with constant velocity, the position along a straight line. A
//! quick flick of the wrist turns a controller at 25-40 rad/s, 75 degrees or more over the 45 ms
//! between a pose and its photons, so its position has to follow an arc: along a straight line
//! the wrist end of the controller leaves the wrist. Position and rotation each following their
//! own acceleration was tried on a Quest 3: the centre of rotation flopped about visibly.
//!
//! So both velocities are taken in the controller's own frame, where a turn about a joint is a
//! constant ratio between them, and change by the same share of their accelerations, which
//! keeps that ratio. SteamVR's own part is handed over as the chord of the arc it should follow.
//! Simulated flicks of 70-140 ms (not measured on a headset) at 90 Hz, 27.5 ms to the photons:
//!
//! |                                 | wrist strays, p95 | angle, RMS |
//! |---------------------------------|-------------------|------------|
//! | constant velocity, 60%          | 9.7 cm            | 27 deg     |
//! | separate accelerations, 70%     | 13.9 cm           | 23 deg     |
//! | rigid, half acceleration, 60%   | 1.0 cm            | 24 deg     |
//! | rigid, half acceleration, 80%   | 1.0 cm            | 25 deg     |
//!
//! How far to predict is a matter of overshoot, which the RMS hides: rigid at 70% felt
//! responsive on the Quest 3, but flew past the end of even small swings, too sloppy to play
//! Beat Saber. Simulated swings of 10-30 degrees, with velocities exact or 6 ms late and noisy:
//!
//! |                                 | past the end, median | behind mid-swing |
//! |---------------------------------|----------------------|------------------|
//! | half acceleration, 70%          | 18-33%               | 14-18 ms         |
//! | braking in full, 35%            | 5-18%                | 21-23 ms         |
//! | braking in full, 20%            | 4-13%                | 24-26 ms         |
//!
//! 25% (braking in full, half acceleration) kept the pivot in place on a Linux tester's Quest 3
//! but barely overshot, with smaller swings than Oculus Link draws at the same refresh rate. 40%
//! with 3/4 of the acceleration gave the swings wanted, but "all over the place": the SteamVR
//! mirror showed a saber rocking 20 degrees from one frame to the next where a swing stopped.
//! A hand recoils there, at 8-11 Hz, and a prediction carries the recoil forward with the rest.
//! Simulated (the `recoil` tests) with a recoil of 6% of each swing, swings of 35-115 degrees in
//! 100-200 ms, 34 ms to the photons, velocities 6 ms late and noisy; jitter is how much more the
//! drawn angle bends from one frame to the next than the hand's:
//!
//! |                                               | swing drawn larger | behind mid-swing | jitter  |
//! |-----------------------------------------------|--------------------|------------------|---------|
//! | 25%, 1/2 acceleration from 2 rad/s, 15 ms     | +18%               | 30.0 ms          | 5.6 deg |
//! | 40%, 3/4 acceleration from 2 rad/s, 15 ms     | +27%               | 27.5 ms          | 7.5 deg |
//! | 40%, 1/2 acceleration from 2 rad/s, 15 ms     | +24%               | 28.5 ms          | 6.7 deg |
//! | 40%, 3/4, 15 ms, velocities smoothed 8 ms     | +24%               | 29.5 ms          | 5.8 deg |
//! | 42%, 3/4 from 4 rad/s, 20 ms, braking 10 ms   | +24%               | 28.0 ms          | 6.6 deg |
//! | 39%, 70% from 4 rad/s, 20 ms, braking 10 ms   | +22%               | 28.5 ms          | 6.3 deg |
//!
//! The acceleration is what throws a recoil forward, and a recoil is slow and brief: fitting it
//! over a longer window averages a recoil out, and believing it only from a faster motion leaves
//! aiming and recoils alone, while a real swing still gets it. Believing less of it, or smoothing
//! the velocities, steadies the saber only as much as it adds lag. A longer window also finds
//! braking later, which carried the biggest swings further past their end (0.37 rad at worst in
//! `follows_swings_without_flying_past_their_end` over 25 ms, 0.27 over 15 ms), so braking is
//! also looked for in the last 10 ms (0.29). Testers wanted that a touch smaller and steadier
//! still: the last row, which also takes the worst of the biggest swings to 0.26 rad.
//!
//! The photon latency itself jumped between 34 and 45 ms every few seconds on that headset (its
//! display stage taking one more vsync), and with it the reach of a swing in the middle of
//! play. The horizon follows the measurement over seconds, not at once.

use crate::DriverPoseState;
use glam::{DQuat, DVec3};
use std::collections::VecDeque;

/// Share of the measured photon latency to predict over. More trails the hand less but flies
/// further past the end of a swing: 70% was too much to play with, 25% swung smaller than Oculus
/// Link (see above).
pub const PHOTON_SHARE: f64 = 0.39;

/// Velocities the acceleration is fitted to: longer averages out more noise and the recoil at
/// the end of a swing (see above), but reports the acceleration later. 15 ms carried the recoil.
const WINDOW_NS: i64 = 20_000_000;
/// Braking is also looked for in this much of the latest history, which finds it sooner:
/// with only the longer window the biggest swings flew further past their end.
const BRAKE_WINDOW_NS: i64 = 10_000_000;
/// Less history than this gives no usable slope; the velocities are then taken as constant.
const MIN_SPAN_NS: i64 = 8_000_000;
const MIN_SAMPLES: usize = 4;
/// How much of the fitted acceleration is believed, but for braking, which is believed in full:
/// underestimating it is what overshoots. Half of it trailed the start of a swing more than it
/// needed to (see above); all of it would follow the noise.
const ACCELERATION_SHARE: f64 = 0.7;
/// The acceleration is taken to fade with this time constant: a swing does not keep it up.
const FADE_S: f64 = 0.06;
/// Metres per radian: weighs linear against angular speed, about a controller's lever arm.
const LEVER_M: f64 = 0.15;
/// The acceleration counts fully from this speed (rad/s, or [`LEVER_M`] of it in m/s) and not
/// at all at rest, where it is mostly noise that would make a held-still controller tremble.
/// Aiming and the recoil after a swing move at a few rad/s, a Beat Saber swing at 10-40: from 2
/// rad/s the recoil was thrown forward (see above).
const FULL_SPEED: f64 = 4.0;
/// How quickly the prediction horizon follows a new photon latency: a jump of a frame, which
/// comes and goes every few seconds, would otherwise change the reach of a swing mid-play.
const HORIZON_FOLLOW_S: f64 = 2.0;
/// Steps the arc is followed in.
const STEPS: usize = 8;

/// Linear and angular velocity (or acceleration) in the controller's frame.
#[derive(Debug, Clone, Copy, Default)]
struct Twist {
    linear: DVec3,
    angular: DVec3,
}

impl Twist {
    fn plus(self, other: Twist, share: f64) -> Twist {
        Twist { linear: self.linear + other.linear * share, angular: self.angular + other.angular * share }
    }

    fn dot(self, other: Twist) -> f64 {
        self.linear.dot(other.linear) / (LEVER_M * LEVER_M) + self.angular.dot(other.angular)
    }
}

/// How the acceleration is taken: the constants above, or others the tests compare them with.
#[derive(Debug, Clone, Copy)]
struct Tuning {
    acceleration_share: f64,
    full_speed: f64,
    window_ns: i64,
    brake_window_ns: i64,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning { acceleration_share: ACCELERATION_SHARE, full_speed: FULL_SPEED, window_ns: WINDOW_NS, brake_window_ns: BRAKE_WINDOW_NS }
    }
}

/// One controller's recent velocities.
#[derive(Debug, Default)]
pub struct SwingPredictor {
    /// Sample time and velocities, oldest first.
    history: VecDeque<(i64, Twist)>,
    /// The horizon predicted over, and the sample it was last moved at.
    horizon: Option<(i64, f64)>,
    tuning: Tuning,
}

impl SwingPredictor {
    /// Forgets the motion so far (the controller was lost or put down).
    pub fn reset(&mut self) {
        self.history.clear();
        self.horizon = None;
    }

    /// Where the controller sampled at `sample_ns` as `state` will be about `horizon_s` later,
    /// with the velocities that take it along the rest of its arc when SteamVR extrapolates
    /// another `steamvr_s` or so. A changed `horizon_s` is taken up over a few seconds. The time
    /// offset stays the sample's. As in [`DriverPoseState`], the angular velocity is in local
    /// space and the linear one is not.
    pub fn predict(&mut self, state: &DriverPoseState, sample_ns: i64, horizon_s: f64, steamvr_s: f64) -> DriverPoseState {
        let now = Twist { linear: state.rotation.inverse() * state.velocity, angular: state.angular_velocity };
        // The clock stepped back (a new session): the history is on another timeline.
        if self.history.back().is_some_and(|(last, _)| sample_ns < last - self.tuning.window_ns) {
            self.reset();
        }
        // A datagram overtaken by a newer one adds nothing to the slope.
        if self.history.back().is_none_or(|(last, _)| sample_ns > *last) {
            self.history.push_back((sample_ns, now));
        }
        while self.history.front().is_some_and(|(t, _)| sample_ns - t > self.tuning.window_ns) {
            self.history.pop_front();
        }
        let horizon_s = match self.horizon {
            Some((at, h)) => {
                let k = 1.0 - (-((sample_ns - at).max(0) as f64 * 1e-9) / HORIZON_FOLLOW_S).exp();
                h + (horizon_s - h) * k
            }
            None => horizon_s,
        };
        let at = self.horizon.map_or(sample_ns, |(at, _)| at.max(sample_ns));
        self.horizon = Some((at, horizon_s));

        let energy = now.dot(now);
        let slope = self.acceleration(self.tuning.window_ns);
        // The part of the slope along the motion, as a multiple of it: negative is braking.
        // Adding a multiple of both velocities leaves the centre of rotation where it is.
        let along_of = |slope: Twist| if energy > 0.0 { slope.dot(now) / energy } else { 0.0 };
        let along = along_of(slope);
        // Braking, from whichever window sees more of it, is believed in full; speeding up only
        // in part, and across the motion likewise.
        let brake = along.min(along_of(self.acceleration(self.tuning.brake_window_ns))).min(0.0);
        let believed = self.tuning.acceleration_share;
        let along_believed = if brake < 0.0 { brake } else { believed * along };
        let acceleration = Twist::default().plus(slope, believed).plus(now, along_believed - believed * along);
        let faded = |t: f64| FADE_S * (1.0 - (-t / FADE_S).exp());
        // One share for both velocities, or the centre of rotation moves. Braking stops the
        // motion at most: it says nothing about a swing back.
        let braking = -acceleration.dot(now) * faded(horizon_s + steamvr_s);
        let limit = if braking > 0.0 { (energy / braking).min(1.0) } else { 1.0 };
        let share = limit * (energy.sqrt() / self.tuning.full_speed).min(1.0);
        let follow = |(mut position, mut rotation): (DVec3, DQuat), from: f64, to: f64| {
            let step = (to - from) / STEPS as f64;
            for i in 0..STEPS {
                let v = now.plus(acceleration, share * faded(from + (i as f64 + 0.5) * step));
                let half = DQuat::from_scaled_axis(v.angular * (step / 2.0));
                position += rotation * half * v.linear * step;
                rotation = (rotation * half * half).normalize();
            }
            (position, rotation)
        };

        let (position, rotation) = follow((state.position, state.rotation), 0.0, horizon_s);
        let (velocity, angular_velocity) = if steamvr_s > 0.0 {
            let end = follow((position, rotation), horizon_s, horizon_s + steamvr_s);
            let turned = rotation.inverse() * end.1;
            // The short way round.
            let turned = if turned.w < 0.0 { -turned } else { turned };
            ((end.0 - position) / steamvr_s, turned.to_scaled_axis() / steamvr_s)
        } else {
            let v = now.plus(acceleration, share * faded(horizon_s));
            (rotation * v.linear, v.angular)
        };
        DriverPoseState { position, rotation, velocity, angular_velocity, ..*state }
    }

    /// The least-squares slopes of the velocities sampled within `window_ns` of the latest.
    fn acceleration(&self, window_ns: i64) -> Twist {
        let Some(&(last, _)) = self.history.back() else {
            return Twist::default();
        };
        let recent = || self.history.iter().filter(|(t, _)| last - t <= window_ns);
        let (Some(&(first, _)), count) = (recent().next(), recent().count()) else {
            return Twist::default();
        };
        if count < MIN_SAMPLES || last - first < MIN_SPAN_NS {
            return Twist::default();
        }
        let seconds = |t: i64| (t - first) as f64 * 1e-9;
        let mean = recent().map(|h| seconds(h.0)).sum::<f64>() / count as f64;
        let spread: f64 = recent().map(|h| (seconds(h.0) - mean).powi(2)).sum();
        recent().fold(Twist::default(), |sum, (t, v)| sum.plus(*v, (seconds(*t) - mean) / spread))
    }
}

#[cfg(test)]
mod recoil;

#[cfg(test)]
mod tests {
    use super::*;

    const STEP_NS: i64 = 2_000_000;
    const STEP_S: f64 = 0.002;
    /// What SteamVR extrapolates by itself, and the measured photon latency (Quest 3, 90 Hz).
    const STEAMVR_S: f64 = 0.022;
    const PHOTONS_S: f64 = 0.0325;

    fn state(angle: f64, omega: f64) -> DriverPoseState {
        DriverPoseState {
            position: DVec3::ZERO,
            rotation: DQuat::from_rotation_x(angle),
            velocity: DVec3::ZERO,
            angular_velocity: DVec3::X * omega,
            time_offset_s: -0.003,
            valid: true,
            tracked: true,
        }
    }

    /// Angle of a saber swung back and forth: minimum-jerk swings of 1.9 rad with short rests.
    fn swings() -> Vec<f64> {
        swings_of(0.95, 60)
    }

    /// Swings between `-reach` and `reach` radians, of `fastest` to twice as many samples.
    fn swings_of(reach: f64, fastest: usize) -> Vec<f64> {
        let mut x = Vec::new();
        let mut from = -reach;
        for i in 0..40 {
            let (steps, rest) = (fastest + (i * 17) % fastest, (i * 23) % 70);
            let to = -from;
            for k in 0..steps {
                let u = k as f64 / steps as f64;
                x.push(from + (to - from) * (10.0 * u.powi(3) - 15.0 * u.powi(4) + 6.0 * u.powi(5)));
            }
            x.extend(std::iter::repeat_n(to, rest));
            from = to;
        }
        x
    }

    /// RMS error at the photons and the furthest past the swings' ends, radians.
    fn score(x: &[f64], mut predict: impl FnMut(&DriverPoseState, i64) -> DriverPoseState) -> (f64, f64) {
        let reach = x.iter().fold(0.0f64, |m, a| m.max(a.abs()));
        let ahead = ((STEAMVR_S + PHOTONS_S) / STEP_S).round() as usize;
        let (mut sum, mut n, mut over) = (0.0, 0, 0.0f64);
        for i in 1..x.len() - ahead {
            let p = predict(&state(x[i], (x[i + 1] - x[i - 1]) / (2.0 * STEP_S)), i as i64 * STEP_NS);
            // SteamVR: q * exp(w dt).
            let q = p.rotation * DQuat::from_scaled_axis(p.angular_velocity * STEAMVR_S);
            let angle = 2.0 * q.x.atan2(q.w);
            sum += (angle - x[i + ahead]).powi(2);
            n += 1;
            over = over.max(angle.abs() - reach);
        }
        ((sum / n as f64).sqrt(), over)
    }

    fn linear(share: f64) -> impl FnMut(&DriverPoseState, i64) -> DriverPoseState {
        move |s, _| {
            let turned = DQuat::from_scaled_axis(s.angular_velocity * (share * PHOTONS_S));
            DriverPoseState { rotation: s.rotation * turned, ..*s }
        }
    }

    #[test]
    fn follows_swings_without_flying_past_their_end() {
        // Whole swings, and small ones (23 degrees) of 80-160 ms.
        for (x, small) in [(swings(), false), (swings_of(0.2, 40), true)] {
            let rigid = |share: f64| {
                let mut p = SwingPredictor::default();
                score(&x, |s, t| p.predict(s, t, share * PHOTONS_S, STEAMVR_S))
            };
            let (rms, over) = rigid(PHOTON_SHARE);
            // The 70% that flew past the end of small swings on a Quest 3.
            let (_, sloppy_over) = rigid(0.7);
            // Constant velocity over the same time, and over the 60% used before.
            let (_, same_over) = score(&x, linear(PHOTON_SHARE));
            let (_, linear_over) = score(&x, linear(0.6));
            let (none_rms, _) = score(&x, linear(0.0));
            println!(
                "rms {rms:.3} (SteamVR alone {none_rms:.3}), over {over:.3} (70% {sloppy_over:.3}), \
                 linear {same_over:.3} and {linear_over:.3}"
            );
            assert!(rms < none_rms, "rms {rms:.3} vs SteamVR alone {none_rms:.3}");
            assert!(over < 0.7 * sloppy_over, "overshoot {over:.3} vs rigid at 70% {sloppy_over:.3}");
            assert!(over < linear_over, "overshoot {over:.3} vs linear at 60% {linear_over:.3}");
            // The worst small swing is a reversal without rest, where any prediction overshoots
            // about as far as a straight line over the same time (a little further with the
            // acceleration fitted over 20 ms); whole swings stay well inside.
            if !small {
                assert!(over < 0.8 * same_over, "overshoot {over:.3} vs linear {same_over:.3}");
            }
        }
    }

    /// A controller flicked about a wrist that stays at the origin, 14 cm behind it.
    #[test]
    fn a_wrist_flick_turns_about_the_wrist() {
        const LEVER: DVec3 = DVec3::new(0.0, 0.03, -0.14);
        let mut p = SwingPredictor::default();
        let x = swings();
        let (mut worst, mut worst_straight) = (0.0f64, 0.0f64);
        // Up to 30 rad/s, as fast as the flicks in a Quest 3's log.
        for i in 1..x.len() - 1 {
            let mut s = state(x[i], (x[i + 1] - x[i - 1]) / STEP_S);
            s.position = s.rotation * LEVER;
            s.velocity = s.rotation * s.angular_velocity.cross(LEVER);
            let out = p.predict(&s, i as i64 * STEP_NS, PHOTON_SHARE * PHOTONS_S, 0.0165);
            // SteamVR asks at different times within a frame.
            for t in [0.011, 0.0165, 0.022] {
                let stray = |s: &DriverPoseState, t: f64| {
                    let rotation = s.rotation * DQuat::from_scaled_axis(s.angular_velocity * t);
                    (s.position + s.velocity * t - rotation * LEVER).length()
                };
                worst = worst.max(stray(&out, t));
                worst_straight = worst_straight.max(stray(&s, t + 0.6 * PHOTONS_S));
            }
        }
        assert!(worst < 0.2 * worst_straight, "{worst:.3} m vs {worst_straight:.3} m in a straight line");
        assert!(worst < 0.05, "{worst:.3} m");
    }

    #[test]
    fn steady_motion_is_linear() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.3, 0.0);
        s.velocity = DVec3::new(1.0, 0.0, -2.0);
        let mut out = s;
        for i in 0..20 {
            out = p.predict(&s, i * STEP_NS, 0.02, STEAMVR_S);
        }
        assert!((out.position - s.velocity * 0.02).length() < 1e-9);
        assert!(out.rotation.angle_between(s.rotation) < 1e-6);
        assert!((out.velocity - s.velocity).length() < 1e-9);
        assert!(out.angular_velocity.length() < 1e-9);
        assert_eq!(out.time_offset_s, s.time_offset_s);
    }

    #[test]
    fn a_new_photon_latency_is_taken_up_over_seconds() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.0, 0.0);
        s.velocity = DVec3::X;
        // Moving at 1 m/s, the position predicted is the horizon in metres.
        let reach = |p: &mut SwingPredictor, i: i64, horizon_s| p.predict(&s, i * STEP_NS, horizon_s, 0.0).position.x;
        assert!((reach(&mut p, 0, 0.014) - 0.014).abs() < 1e-9);
        // About what one frame more at 90 Hz adds.
        let after = reach(&mut p, 1, 0.0187);
        assert!(after - 0.014 < 1e-5, "{after}");
        let mut last = after;
        // 30 s.
        for i in 2..15_000 {
            last = reach(&mut p, i, 0.0187);
        }
        assert!((last - 0.0187).abs() < 1e-5, "{last}");
    }

    #[test]
    fn braking_never_reverses() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.0, 0.0);
        for i in 0..10 {
            s.velocity = DVec3::X * (5.0 - 0.5 * i as f64);
            let out = p.predict(&s, i * STEP_NS, 0.03, STEAMVR_S);
            assert!(out.velocity.x >= -1e-9, "{}", out.velocity.x);
            assert!(out.position.x >= 0.0);
        }
    }

    #[test]
    fn a_clock_step_or_reset_forgets_the_motion() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.0, 0.0);
        for i in 0..10 {
            s.velocity = DVec3::X * i as f64;
            p.predict(&s, 1_000_000_000 + i * STEP_NS, 0.02, STEAMVR_S);
        }
        let out = p.predict(&s, 0, 0.02, STEAMVR_S);
        assert_eq!(p.history.len(), 1);
        assert!((out.velocity - s.velocity).length() < 1e-9);
        p.reset();
        assert!(p.history.is_empty());
    }
}
