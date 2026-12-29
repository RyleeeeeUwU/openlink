//! How far ahead the head has to be predicted.
//!
//! SteamVR is given head poses that the headset has already predicted, renders with the newest one
//! as it is, and sends its pose back with the picture. So the time to predict over is the time from
//! a sample to the moment the picture rendered from it is seen. Every sample's pose is different
//! while the head moves, which tells exactly which one a picture was rendered from: its age when
//! the picture is seen is that time, whatever the prediction was and however well it went.
//!
//! It used to be worked out from how far turning heads were ahead of or behind their pictures,
//! every 5 s and half of the way each time. That also saw the prediction's own errors, and it was
//! late: when a loading game doubled the latency for a few seconds, the head was predicted up to
//! 28 ms too far for the next ones (a tester's log), and each correction moved the world at once.

use glam::{Quat, Vec3};
use openlink_protocol::Pose;
use std::collections::VecDeque;

/// Until pictures have been measured.
const FIRST_GUESS_NS: f64 = 48e6;
/// Never predicted further than this: a stall says nothing about where the head is going.
const LONGEST_NS: f64 = 100e6;
/// Sent samples are remembered this long.
const REMEMBER_NS: i64 = 300_000_000;
/// How much the pose has to change around a sample to tell it from its neighbours: radians plus
/// metres per second. 15 degrees or 26 cm a second.
const MOVING_PER_S: f32 = 0.26;
/// The time around a sample that is measured over.
const AROUND_NS: i64 = 10_000_000;
/// A picture's pose has to be this close to a sample's, in time at the head's speed.
const SAME_WITHIN_S: f32 = 0.002;
/// The median of this many pictures is followed, so that a few late ones do not count.
const USUAL_OVER: usize = 31;
/// Fewer say nothing yet.
const ENOUGH: usize = 8;
/// Time constant for following it. Each change moves the world with the head's speed, so it has
/// to be spread over many pictures.
const FOLLOW_S: f64 = 1.0;

/// Matches pictures to the head samples they were rendered from.
#[derive(Debug)]
pub struct HeadTiming {
    /// Samples sent: when they were taken, and the predicted pose.
    sent: VecDeque<(i64, Pose)>,
    ages: VecDeque<i64>,
    /// The age in use, and when the picture it was last moved at was seen.
    age_ns: f64,
    last_seen_ns: Option<i64>,
}

impl HeadTiming {
    pub const fn new() -> Self {
        Self { sent: VecDeque::new(), ages: VecDeque::new(), age_ns: FIRST_GUESS_NS, last_seen_ns: None }
    }

    /// Time from a sample to when it is seen: how far ahead to predict the head.
    pub fn age_ns(&self) -> i64 {
        self.age_ns as i64
    }

    /// `pose` was sent for the sample taken at `sample_ns`.
    pub fn sent(&mut self, sample_ns: i64, pose: Pose) {
        self.sent.push_back((sample_ns, pose));
        while self.sent.front().is_some_and(|s| s.0 < sample_ns - REMEMBER_NS) {
            self.sent.pop_front();
        }
    }

    /// The space poses are given in has moved, or the connection is another: samples sent before
    /// are not to be found in pictures.
    pub fn forget_samples(&mut self) {
        self.sent.clear();
        self.ages.clear();
        self.last_seen_ns = None;
    }

    /// A new picture, rendered with `pose`, is seen at `seen_ns`. Returns the age of its sample,
    /// if it can be told.
    pub fn seen(&mut self, pose: &Pose, seen_ns: i64) -> Option<i64> {
        let age = seen_ns - self.find(pose, seen_ns)?;
        self.ages.push_back(age);
        if self.ages.len() > USUAL_OVER {
            self.ages.pop_front();
        }
        if self.ages.len() >= ENOUGH {
            let mut sorted: Vec<i64> = self.ages.iter().copied().collect();
            sorted.sort_unstable();
            let usual = (sorted[sorted.len() / 2] as f64).min(LONGEST_NS);
            // One frame's step at most: pictures that told nothing are not made up for at once.
            let dt = self.last_seen_ns.map_or(0.0, |last| (seen_ns - last) as f64 * 1e-9).clamp(0.0, 0.015);
            self.age_ns += (usual - self.age_ns) * (1.0 - (-dt / FOLLOW_S).exp());
        }
        self.last_seen_ns = Some(seen_ns);
        Some(age)
    }

    /// When the sample with `pose` was taken.
    fn find(&self, pose: &Pose, seen_ns: i64) -> Option<i64> {
        let before = self.sent.partition_point(|s| s.0 < seen_ns);
        let (i, off) = (0..before)
            .map(|i| (i, apart(&self.sent[i].1, pose)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        let at = self.sent[i].0;
        let first = self.sent.partition_point(|s| s.0 < at - AROUND_NS);
        let last = self.sent.partition_point(|s| s.0 <= at + AROUND_NS) - 1;
        let (first, last) = (&self.sent[first], &self.sent[last]);
        let seconds = (last.0 - first.0) as f32 * 1e-9;
        let speed = apart(&first.1, &last.1) / seconds;
        (seconds > 0.0 && speed > MOVING_PER_S && off < speed * SAME_WITHIN_S).then_some(at)
    }
}

impl Default for HeadTiming {
    fn default() -> Self {
        Self::new()
    }
}

/// How different two poses are: radians plus metres.
fn apart(a: &Pose, b: &Pose) -> f32 {
    // From the difference of the quaternions: the arc cosine of their product is rounded to
    // 0.03 degrees around zero, half of what lies between two samples.
    let (p, q) = (Quat::from_array(a.orientation), Quat::from_array(b.orientation));
    let turned = 2.0 * (p - q).length().min((p + q).length());
    turned + Vec3::from_array(a.position).distance(Vec3::from_array(b.position))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    const SAMPLE_NS: i64 = 2_000_000;
    const FRAME_NS: i64 = 11_111_111;

    /// A head looking around and swaying, `speed` times as fast as a player's.
    fn head(t_ns: i64, speed: f32) -> Pose {
        let t = t_ns as f32 * 1e-9 * speed;
        Pose {
            position: [0.05 * (TAU * 0.9 * t).sin(), 1.6 + 0.02 * (TAU * 1.3 * t).cos(), 0.0],
            orientation: Quat::from_rotation_y(0.4 * (TAU * 0.7 * t).sin()).to_array(),
        }
    }

    /// Plays `seconds` from `start` with pictures `age(t)` old; the predicted age after each.
    fn play(timing: &mut HeadTiming, start: i64, seconds: f32, speed: f32, age: impl Fn(i64) -> i64) -> Vec<f64> {
        let end = start + (seconds * 1e9) as i64;
        let (mut sample, mut used) = (start, Vec::new());
        let mut seen = start + 150_000_000;
        while seen < end {
            while sample <= seen {
                // What is sent is a prediction; only that it comes back matters.
                timing.sent(sample, head(sample + 40_000_000, speed));
                sample += SAMPLE_NS;
            }
            let rendered = (seen - age(seen)) / SAMPLE_NS * SAMPLE_NS;
            timing.seen(&head(rendered + 40_000_000, speed), seen);
            used.push(timing.age_ns() as f64 * 1e-6);
            seen += FRAME_NS;
        }
        used
    }

    #[test]
    fn finds_the_age_of_pictures() {
        for age in [35_000_000, 60_000_000, 85_000_000] {
            let used = play(&mut HeadTiming::new(), 0, 10.0, 1.0, |_| age);
            // Samples are 2 ms apart, so an age is known to that.
            assert!((used.last().unwrap() - age as f64 * 1e-6).abs() < 2.0, "{age}: {:?}", used.last());
        }
    }

    #[test]
    fn a_still_head_tells_nothing() {
        let mut timing = HeadTiming::new();
        let used = play(&mut timing, 0, 5.0, 0.0, |_| 90_000_000);
        assert_eq!(used.last(), Some(&(FIRST_GUESS_NS * 1e-6)));
    }

    #[test]
    fn a_stall_is_over_within_seconds_and_changes_are_gradual() {
        let (from, to) = (4_000_000_000, 8_000_000_000);
        let used = play(&mut HeadTiming::new(), 0, 16.0, 1.0, |t| if (from..to).contains(&t) { 120_000_000 } else { 50_000_000 });
        let at = |s: f64| used[((s - 0.15) * 1e9 / FRAME_NS as f64) as usize];
        assert!((at(3.9) - 50.0).abs() < 2.5, "{}", at(3.9));
        assert!(used.iter().all(|&a| a <= LONGEST_NS * 1e-6));
        assert!((at(12.0) - 50.0).abs() < 4.0, "{}", at(12.0));
        // At a metre a second this moves the world by less than a millimetre a picture.
        assert!(used.windows(2).all(|w| (w[1] - w[0]).abs() < 1.0));
    }

    #[test]
    fn single_late_pictures_do_not_count() {
        let used = play(&mut HeadTiming::new(), 0, 10.0, 1.0, |t| if t / FRAME_NS % 5 == 0 { 95_000_000 } else { 50_000_000 });
        assert!((used.last().unwrap() - 50.0).abs() < 2.0, "{:?}", used.last());
    }

    #[test]
    fn poses_of_another_space_match_nothing() {
        let mut timing = HeadTiming::new();
        for i in 0..100 {
            timing.sent(i * SAMPLE_NS, head(i * SAMPLE_NS, 1.0));
        }
        let mut moved = head(50 * SAMPLE_NS, 1.0);
        assert_eq!(timing.seen(&moved, 100 * SAMPLE_NS), Some(50 * SAMPLE_NS));
        moved.position[2] += 0.5;
        assert_eq!(timing.seen(&moved, 100 * SAMPLE_NS), None);
        timing.forget_samples();
        assert_eq!(timing.seen(&head(50 * SAMPLE_NS, 1.0), 100 * SAMPLE_NS), None);
    }
}
