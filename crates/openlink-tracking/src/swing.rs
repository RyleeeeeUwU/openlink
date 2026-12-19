//! Carrying a controller's pose part of the way to the photons, following how the swing speeds
//! up and slows down.
//!
//! SteamVR extrapolates with constant velocity. Over the 50 ms or so between a pose and its
//! photons that leaves only bad choices for a fast swing: predict part of the way and the
//! controller trails the hand, or all the way and it flies past where the swing stops.
//! Swings of 120-240 ms, simulated (not measured on a headset) at the latencies of a Quest 3
//! at 90 Hz, 22 ms by SteamVR and 32.5 ms to the photons:
//!
//! | over the photon latency     | trails by | overshoot, p99 | worst  |
//! |-----------------------------|-----------|----------------|--------|
//! | constant velocity, 60%      | 19.5 ms   | 25 deg         | 33 deg |
//! | constant velocity, 100%     | 12 ms     | 40 deg         | 51 deg |
//! | with acceleration, 70%      | 11 ms     | 20 deg         | 28 deg |
//! | with acceleration, 80%      | 8 ms      | 23 deg         | 33 deg |

use crate::DriverPoseState;
use glam::{DQuat, DVec3};
use std::collections::VecDeque;

/// Share of the measured photon latency to predict over. 80% trails less (see above), but with
/// velocities 6 ms late and noisier its worst overshoot was above constant velocity's at 60%;
/// 70% stayed below it.
pub const PHOTON_SHARE: f64 = 0.7;

/// Velocities the acceleration is fitted to: longer averages out more noise, but reports the
/// acceleration later.
const WINDOW_NS: i64 = 15_000_000;
/// Less history than this gives no usable slope; prediction is then linear.
const MIN_SPAN_NS: i64 = 8_000_000;
const MIN_SAMPLES: usize = 4;
/// The acceleration is taken to fade with this time constant: a swing does not keep it up.
const FADE_S: f64 = 0.06;
/// The acceleration counts fully from these speeds and not at all at rest, where it is mostly
/// noise that would make a held-still controller tremble.
const FULL_SPEED: f64 = 0.3;
const FULL_ANGULAR_SPEED: f64 = 2.0;

/// One controller's recent velocities.
#[derive(Debug, Default)]
pub struct SwingPredictor {
    /// Sample time, linear and angular velocity (world space), oldest first.
    history: VecDeque<(i64, DVec3, DVec3)>,
}

impl SwingPredictor {
    /// Forgets the motion so far (the controller was lost or put down).
    pub fn reset(&mut self) {
        self.history.clear();
    }

    /// Where the controller sampled at `sample_ns` as `state` will be `horizon_s` later, with
    /// the velocity it will have then, for SteamVR to extrapolate the rest of the way. The
    /// time offset stays the sample's. `state.angular_velocity` is in local space.
    pub fn predict(&mut self, state: &DriverPoseState, sample_ns: i64, horizon_s: f64) -> DriverPoseState {
        let omega = state.rotation * state.angular_velocity;
        match self.history.back() {
            // The clock stepped back (a new session): the history is on another timeline.
            Some((last, ..)) if sample_ns < last - WINDOW_NS => self.history.clear(),
            _ => {}
        }
        // A datagram overtaken by a newer one adds nothing to the slope.
        if self.history.back().is_none_or(|(last, ..)| sample_ns > *last) {
            self.history.push_back((sample_ns, state.velocity, omega));
        }
        while self.history.front().is_some_and(|(t, ..)| sample_ns - t > WINDOW_NS) {
            self.history.pop_front();
        }

        let (linear, angular) = self.acceleration();
        let (moved, velocity) = advance(state.velocity, linear, horizon_s, FULL_SPEED);
        let (turned, omega) = advance(omega, angular, horizon_s, FULL_ANGULAR_SPEED);
        let rotation = (DQuat::from_scaled_axis(turned) * state.rotation).normalize();
        DriverPoseState {
            position: state.position + moved,
            rotation,
            velocity,
            angular_velocity: rotation.inverse() * omega,
            ..*state
        }
    }

    /// Least-squares slopes of the linear and angular velocity.
    fn acceleration(&self) -> (DVec3, DVec3) {
        let (Some(first), Some(last)) = (self.history.front(), self.history.back()) else {
            return (DVec3::ZERO, DVec3::ZERO);
        };
        if self.history.len() < MIN_SAMPLES || last.0 - first.0 < MIN_SPAN_NS {
            return (DVec3::ZERO, DVec3::ZERO);
        }
        let seconds = |t: i64| (t - first.0) as f64 * 1e-9;
        let mean = self.history.iter().map(|h| seconds(h.0)).sum::<f64>() / self.history.len() as f64;
        let (mut linear, mut angular, mut spread) = (DVec3::ZERO, DVec3::ZERO, 0.0);
        for (t, v, w) in &self.history {
            let dt = seconds(*t) - mean;
            linear += *v * dt;
            angular += *w * dt;
            spread += dt * dt;
        }
        (linear / spread, angular / spread)
    }
}

/// Displacement over `h` seconds and the velocity after them, from velocity `v` under an
/// acceleration fading from `a`.
fn advance(v: DVec3, a: DVec3, h: f64, full_speed: f64) -> (DVec3, DVec3) {
    let faded = FADE_S * (1.0 - (-h / FADE_S).exp());
    let gain = a * faded;
    // Braking stops the motion at most: it says nothing about a swing back.
    let braking = -gain.dot(v);
    let limit = if braking > 0.0 { (v.length_squared() / braking).min(1.0) } else { 1.0 };
    let share = limit * (v.length() / full_speed).min(1.0);
    (v * h + a * (share * FADE_S * (h - faded)), v + gain * share)
}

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
        let mut x = Vec::new();
        let mut from = -0.95;
        for i in 0..40 {
            let (steps, rest) = (60 + (i * 17) % 60, (i * 23) % 70);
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
    fn score(mut predict: impl FnMut(&DriverPoseState, i64) -> DriverPoseState) -> (f64, f64) {
        let x = swings();
        let ahead = ((STEAMVR_S + PHOTONS_S) / STEP_S).round() as usize;
        let (mut sum, mut n, mut over) = (0.0, 0, 0.0f64);
        for i in 1..x.len() - ahead {
            let p = predict(&state(x[i], (x[i + 1] - x[i - 1]) / (2.0 * STEP_S)), i as i64 * STEP_NS);
            // SteamVR: q * exp(w dt).
            let q = p.rotation * DQuat::from_scaled_axis(p.angular_velocity * STEAMVR_S);
            let angle = 2.0 * q.x.atan2(q.w);
            sum += (angle - x[i + ahead]).powi(2);
            n += 1;
            over = over.max(angle.abs() - 0.95);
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
    fn follows_swings_closer_without_overshooting_more() {
        let mut p = SwingPredictor::default();
        let (rms, over) = score(|s, t| p.predict(s, t, PHOTON_SHARE * PHOTONS_S));
        let (linear_rms, linear_over) = score(linear(0.6));
        let (_, full_over) = score(linear(1.0));
        assert!(rms < 0.8 * linear_rms, "rms {rms:.3} vs linear {linear_rms:.3}");
        assert!(over < linear_over, "overshoot {over:.3} vs linear {linear_over:.3}");
        assert!(over < 0.8 * full_over, "overshoot {over:.3} vs full linear {full_over:.3}");
    }

    #[test]
    fn steady_motion_is_linear() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.3, 5.0);
        s.velocity = DVec3::new(1.0, 0.0, -2.0);
        let mut out = s;
        for i in 0..20 {
            out = p.predict(&s, i * STEP_NS, 0.02);
        }
        assert!((out.position - s.velocity * 0.02).length() < 1e-9);
        assert!(out.rotation.angle_between(DQuat::from_rotation_x(0.4)) < 1e-6);
        assert!((out.velocity - s.velocity).length() < 1e-9);
        assert!((out.angular_velocity - s.angular_velocity).length() < 1e-9);
        assert_eq!(out.time_offset_s, s.time_offset_s);
    }

    #[test]
    fn braking_never_reverses() {
        let mut p = SwingPredictor::default();
        let mut s = state(0.0, 0.0);
        for i in 0..10 {
            s.velocity = DVec3::X * (5.0 - 0.5 * i as f64);
            let out = p.predict(&s, i * STEP_NS, 0.03);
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
            p.predict(&s, 1_000_000_000 + i * STEP_NS, 0.02);
        }
        let out = p.predict(&s, 0, 0.02);
        assert_eq!(p.history.len(), 1);
        assert!((out.velocity - s.velocity).length() < 1e-9);
        p.reset();
        assert!(p.history.is_empty());
    }
}
