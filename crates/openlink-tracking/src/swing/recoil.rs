//! Beat Saber-like swings that stop with a recoil, to weigh how large a swing is drawn against
//! how steadily. Swings of 35-115 degrees in 100-200 ms with rests of up to 200 ms; after each,
//! the hand recoils by 6% of the swing at 8-11 Hz, dying out over about 60 ms; a small tremor
//! throughout. The recoil is modelled on the SteamVR mirror of a tester's run, not measured.
//! `cargo test -p openlink-tracking --release recoil::report -- --ignored --nocapture` prints a
//! table for weighing other tunings.

use super::*;
use std::f64::consts::TAU;

const STEP_S: f64 = 0.002;
const STEP_NS: i64 = 2_000_000;
/// Sample to vsync: what SteamVR extrapolates.
const STEAMVR_S: f64 = 1.5 / 90.0;
/// A Quest 3's median over USB at 90 Hz, and what it jumped to every few seconds.
const PHOTONS_S: f64 = 0.034;
const PHOTONS_SLOW_S: f64 = 0.045;
const RECOIL: f64 = 0.06;

struct Swing {
    start: usize,
    end: usize,
    next: usize,
    from: f64,
    to: f64,
}

fn uniform(seed: &mut u64) -> f64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    ((*seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
}

/// A saber's angle every 2 ms, and its swings.
fn motion(seed: u64) -> (Vec<f64>, Vec<Swing>) {
    let mut r = seed;
    let mut x = vec![-0.6; 50];
    let mut swings = Vec::new();
    let mut from = -0.6f64;
    for _ in 0..80 {
        let reach = 0.3 + 0.35 * (uniform(&mut r) + 1.0);
        let to = -from.signum() * reach;
        let steps = ((0.10 + 0.05 * (uniform(&mut r) + 1.0)) / STEP_S) as usize;
        let rest = ((0.1 * (uniform(&mut r) + 1.0)) / STEP_S) as usize;
        let start = x.len();
        for k in 0..steps {
            let u = k as f64 / steps as f64;
            x.push(from + (to - from) * (10.0 * u.powi(3) - 15.0 * u.powi(4) + 6.0 * u.powi(5)));
        }
        let end = x.len();
        x.extend(std::iter::repeat_n(to, rest));
        swings.push(Swing { start, end, next: x.len(), from, to });
        from = to;
    }
    x.extend(std::iter::repeat_n(from, 100));
    for s in &swings {
        let hz = 8.0 + 1.5 * (uniform(&mut r) + 1.0);
        let size = RECOIL * (s.to - s.from);
        for k in s.end..(s.end + 150).min(x.len()) {
            let t = (k - s.end) as f64 * STEP_S;
            x[k] += size * (TAU * hz * t).sin() * (-t / 0.06).exp() * (1.0 - (-t / 0.006).exp());
        }
    }
    let (p1, p2) = (uniform(&mut r) * 3.0, uniform(&mut r) * 3.0);
    for (k, v) in x.iter_mut().enumerate() {
        let t = k as f64 * STEP_S;
        *v += 0.0025 * ((TAU * 8.3 * t + p1).sin() + (TAU * 11.7 * t + p2).sin());
    }
    (x, swings)
}

#[derive(Debug, Default, Clone, Copy)]
struct Score {
    /// How much larger than the hand's a swing is drawn, from one turn to the next, percent.
    larger: f64,
    /// How far behind the hand the drawn saber is at a swing's full speed, ms.
    behind_ms: f64,
    /// RMS of how much more the drawn angle bends than the hand's from one frame to the next
    /// (12 ms apart), degrees.
    jitter_deg: f64,
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Velocities `late` samples old and off by up to `noise` rad/s, as the headset's may be.
fn run(tuning: Tuning, share: f64, photons: f64, late: usize, noise: f64, seed: u64) -> Score {
    let (x, swings) = motion(seed);
    let ahead = ((STEAMVR_S + photons) / STEP_S).round() as usize;
    let mut p = SwingPredictor { tuning, ..Default::default() };
    let mut r = seed ^ 0x5eed;
    let mut shown = vec![f64::NAN; x.len()];
    for i in 1 + late..x.len() - ahead - 1 {
        let j = i - late;
        let omega = (x[j + 1] - x[j - 1]) / (2.0 * STEP_S) + noise * uniform(&mut r);
        let s = DriverPoseState {
            position: DVec3::ZERO,
            rotation: DQuat::from_rotation_x(x[i]),
            velocity: DVec3::ZERO,
            angular_velocity: DVec3::X * omega,
            time_offset_s: -0.003,
            valid: true,
            tracked: true,
        };
        let out = p.predict(&s, i as i64 * STEP_NS, share * photons, STEAMVR_S);
        // SteamVR: q * exp(w dt).
        let q = out.rotation * DQuat::from_scaled_axis(out.angular_velocity * STEAMVR_S);
        shown[i + ahead] = 2.0 * q.x.atan2(q.w);
    }
    let (mut larger, mut behind) = (Vec::new(), Vec::new());
    for s in &swings[2..swings.len() - 2] {
        let dir = (s.to - s.from).signum();
        let span = |v: &[f64]| {
            let w = s.start - 40..s.next;
            let hi = w.clone().map(|k| v[k] * dir).fold(f64::MIN, f64::max);
            hi - w.map(|k| v[k] * dir).fold(f64::MAX, f64::min)
        };
        larger.push(100.0 * (span(&shown) / span(&x) - 1.0));
        let k = (s.start + 1..s.end - 1)
            .max_by(|a, b| (x[a + 1] - x[a - 1]).abs().total_cmp(&(x[b + 1] - x[b - 1]).abs()))
            .unwrap();
        behind.push(1000.0 * (x[k] - shown[k]) / ((x[k + 1] - x[k - 1]) / (2.0 * STEP_S)));
    }
    let (mut jitter, mut n) = (0.0, 0);
    for k in (swings[2].start..swings[swings.len() - 3].next).step_by(6) {
        let bend = |v: &[f64]| v[k + 6] - 2.0 * v[k] + v[k - 6];
        jitter += (bend(&shown) - bend(&x)).powi(2);
        n += 1;
    }
    Score { larger: median(larger), behind_ms: median(behind), jitter_deg: (jitter / n as f64).sqrt().to_degrees() }
}

/// Averaged over a few runs.
fn score(tuning: Tuning, share: f64, photons: f64, late: usize, noise: f64) -> Score {
    let seeds = [1, 2, 3, 4];
    let mut sum = Score::default();
    for seed in seeds {
        let s = run(tuning, share, photons, late, noise, seed);
        sum.larger += s.larger / seeds.len() as f64;
        sum.behind_ms += s.behind_ms / seeds.len() as f64;
        sum.jitter_deg += s.jitter_deg / seeds.len() as f64;
    }
    sum
}

/// 0.2.0: steady, but swung smaller than Oculus Link.
const STEADY: (Tuning, f64) = (Tuning { acceleration_share: 0.5, full_speed: 2.0, window_ns: 15_000_000, brake_window_ns: 15_000_000 }, 0.25);
/// Its successor: the swings wanted, but "all over the place".
const WOBBLY: (Tuning, f64) = (Tuning { acceleration_share: 0.75, full_speed: 2.0, window_ns: 15_000_000, brake_window_ns: 15_000_000 }, 0.40);

#[test]
fn keeps_the_larger_swings_but_not_the_wobble() {
    for (photons, late, noise) in [(PHOTONS_S, 3, 1.0), (PHOTONS_SLOW_S, 3, 1.0), (PHOTONS_S, 0, 0.0)] {
        let now = score(Tuning::default(), PHOTON_SHARE, photons, late, noise);
        let steady = score(STEADY.0, STEADY.1, photons, late, noise);
        let wobbly = score(WOBBLY.0, WOBBLY.1, photons, late, noise);
        println!("{photons} s, {late} late, noise {noise}: now {now:.2?}\n  steady {steady:.2?}\n  wobbly {wobbly:.2?}");
        assert!(now.jitter_deg < 0.85 * wobbly.jitter_deg, "jitter {now:?} vs {wobbly:?}");
        assert!(now.behind_ms < wobbly.behind_ms + 1.5, "lag {now:?} vs {wobbly:?}");
        assert!(now.behind_ms < steady.behind_ms - 1.0, "lag {now:?} vs {steady:?}");
        // Testers settled between the two: smaller than the wobbly tuning's, by at most 7% of
        // the hand's swing, and still larger than 0.2.0's.
        let ok = now.larger < wobbly.larger && now.larger > wobbly.larger - 7.0 && now.larger > steady.larger + 1.5;
        assert!(ok, "swing {now:?} vs {steady:?} and {wobbly:?}");
    }
}

#[test]
#[ignore]
fn report() {
    let tuning = |acceleration_share, full_speed, window_ms: i64, brake_ms: i64| Tuning {
        acceleration_share,
        full_speed,
        window_ns: window_ms * 1_000_000,
        brake_window_ns: brake_ms * 1_000_000,
    };
    let rows = [
        ("0.2.0", STEADY.0, STEADY.1),
        ("before", WOBBLY.0, WOBBLY.1),
        ("42%, 3/4 acceleration", tuning(0.75, 4.0, 20, 10), 0.42),
        ("now", Tuning::default(), PHOTON_SHARE),
        ("1/2 acceleration, 15 ms", tuning(0.5, 2.0, 15, 15), 0.40),
        ("from 2 rad/s, 15 ms", tuning(0.75, 2.0, 15, 15), 0.42),
        ("from 4 rad/s, 15 ms", tuning(0.75, 4.0, 15, 15), 0.42),
        ("from 4 rad/s, 20 ms", tuning(0.75, 4.0, 20, 20), 0.42),
        ("from 4 rad/s, 25/10 ms", tuning(0.75, 4.0, 25, 10), 0.42),
    ];
    println!("larger %, behind ms, jitter deg: 34 ms exact | 34 ms, velocities 6 ms late, noisy | 45 ms, same");
    for (name, t, share) in rows {
        let mut line = format!("{name:<26}");
        for (photons, late, noise) in [(PHOTONS_S, 0, 0.0), (PHOTONS_S, 3, 1.0), (PHOTONS_SLOW_S, 3, 1.0)] {
            let s = score(t, share, photons, late, noise);
            line += &format!(" | {:+5.1} {:4.1} {:4.2}", s.larger, s.behind_ms, s.jitter_deg);
        }
        println!("{line}");
    }
}
