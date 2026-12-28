//! Which decoded picture each display frame shows, and how early pictures should arrive.
//!
//! Every picture is stamped with the SteamVR vsync it was made for, and that vsync runs at the
//! display's rate, so pictures normally arrive a fixed time after their stamps. Knowing that
//! usual time and when display frames start is enough to tell which display frame a picture
//! belongs on however late it came, and how long before its display frame it usually arrives.
//!
//! That margin is pure delay, so it is kept as short as the pictures' punctuality allows: SteamVR's
//! vsync is shifted ([`Correction::shift_ns`]) until they arrive [`Pictures::margin_ns`] early.

use std::collections::VecDeque;

/// The margin pictures arrive with. Up to 6 ms are given if they need it, which is what every
/// stream got before the margin followed the measured spread. Over a USB cable 99% of the pictures
/// come within 2 ms of their usual time; 3 ms leave room for that and for the time the
/// correction needs to follow a change (a song starting takes 1-2 ms more decoding than a menu).
const MARGIN_NS: std::ops::RangeInclusive<i64> = 3_000_000..=6_000_000;
/// Added to the measured spread: display frames do not start perfectly evenly either.
const RESERVE_NS: i64 = 1_000_000;
/// Pictures the usual arrival time is the median of: a quarter of a second, so that a stall of
/// a few pictures does not move it and a change in the stream does within a moment.
const USUAL_OVER: usize = 21;
/// Pictures the spread is measured over, about ten seconds.
const SPREAD_OVER: usize = 900;
/// Fewer pictures than this say nothing about the usual arrival time yet.
const ENOUGH: usize = 8;
/// Time between corrections of the vsync's phase.
const CORRECT_EVERY_NS: i64 = 2_000_000_000;
/// Pictures in a row whose most punctual one tells whether to bring the next correction forward:
/// it does if pictures arrive with less than two thirds of the margin. Decoding can take 2.5 ms
/// longer from one moment to the next (a dark menu, then a song), and then some pictures would
/// miss their display frame until the regular correction. That delays every picture. A PC that is
/// busy with something else also makes half of them late, for seconds, but hardly ever this many
/// in a row: going by the usual arrival time, such a stretch shifted the vsync by 5 ms for nothing.
const SHORT_OVER: usize = 12;
/// How much earlier than usual the most punctual of [`SHORT_OVER`] pictures comes (0.6-0.8 ms on
/// average in recordings of a Quest 3 on a USB cable).
const PUNCTUAL_LEAD_NS: i64 = 750_000;
/// Time a shift needs to take effect: the driver spreads it over vsyncs, 0.1 ms each.
const SETTLE_NS: i64 = 500_000_000;
/// Arrival times this far from the usual one mean another clock: a restarted or different PC.
const OTHER_CLOCK_NS: i64 = 1_000_000_000;
/// Decoded pictures allowed to wait. One picture per display frame keeps motion smooth when
/// decode times jitter; a longer backlog is latency, so the oldest are dropped.
const MAX_BACKLOG: usize = 2;
/// Display frames a standing backlog of pictures that are not late is tolerated before one is
/// skipped (a late picture is skipped at once, see [`Pictures::next`]). A picture can arrive
/// more than a frame ahead of its display frame when SteamVR hands a frame over early, so a
/// short backlog is not by itself latency; one that stands this long is.
const CATCH_UP_AFTER: u32 = 30;

/// How long after a display frame's start a picture that is not there yet is waited for.
///
/// The headset's runtime starts the app's frame so that drawing ends about 15 ms before the
/// picture is lit, and its compositor needs it by 12.4 ms before (Quest 3 at 90 Hz). In a test
/// that made pictures come late on purpose, 940 display frames waited up to 3.4 ms and none was
/// missed: after a frame that took longer, the runtime starts the next one earlier. Shorter at
/// higher rates, where it has less time to give.
pub fn wait_ns(period_ns: i64) -> i64 {
    (period_ns / 6).clamp(0, 2_000_000)
}

/// Display time a [`DisplayPeriod`] measurement spans.
const MEASURE_NS: i64 = 3_000_000_000;
/// Display frames that may pass between two of the app's without starting over: how many it was
/// is certain while they add up to less than half a period of error (at 2% off, 25 frames).
const MEASURE_GAP: i64 = 20;

/// The display's real frame period, from the times the runtime predicts for the app's frames.
///
/// The display is not exactly as fast as it claims: a Quest 2 runs at 79.8, 89.8 and 119.7 Hz
/// while its runtime says 80, 90 and 120. The periods are therefore counted from one frame to
/// the next, where that error is far too small to matter. Dividing the whole 3 s by the nominal
/// period instead found one period too many on that headset (241 for 240), so SteamVR was paced
/// to 80.13, 90.13 and 120.03 Hz: up to 4 ms more every second than the phase corrections can
/// take back, and every few seconds a picture too many that had to be dropped.
#[derive(Debug, Default)]
pub struct DisplayPeriod {
    /// Display time the measurement began at, and of the last frame.
    span: Option<(i64, i64)>,
    periods: i64,
    nominal_ns: i64,
}

impl DisplayPeriod {
    /// The app's next frame will be shown at `display_ns`; the runtime calls the period
    /// `nominal_ns`. Every few seconds, returns the measured one.
    pub fn frame(&mut self, display_ns: i64, nominal_ns: i64) -> Option<i64> {
        if nominal_ns <= 0 {
            return None;
        }
        // Another refresh rate: what was counted is of no use.
        if (nominal_ns - self.nominal_ns).abs() > self.nominal_ns / 100 {
            self.span = None;
        }
        self.nominal_ns = nominal_ns;
        let steps = self.span.map(|(_, last)| (display_ns - last + nominal_ns / 2).div_euclid(nominal_ns));
        let (Some((began, _)), Some(steps @ 0..=MEASURE_GAP)) = (self.span, steps) else {
            self.span = Some((display_ns, display_ns));
            self.periods = 0;
            return None;
        };
        self.span = Some((began, display_ns));
        self.periods += steps;
        if display_ns - began < MEASURE_NS || self.periods == 0 {
            return None;
        }
        let measured = (display_ns - began) / self.periods;
        self.span = Some((display_ns, display_ns));
        self.periods = 0;
        Some(measured)
    }
}

/// How to move SteamVR's vsync so that pictures arrive with the right margin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Correction {
    /// How long before their display frame pictures arrive now, and should.
    pub early_ns: i64,
    pub margin_ns: i64,
    /// Later (+) or earlier (-).
    pub shift_ns: i64,
}

/// Decoded pictures waiting to be shown, and the timing learned from them. Times are this
/// device's monotonic clock; stamps are the PC's, and only their differences matter.
pub struct Pictures<T> {
    /// `(stamp, arrival, picture)`, oldest first.
    waiting: VecDeque<(i64, i64, T)>,
    /// Stamp to arrival of the last pictures, and their median.
    arrivals: VecDeque<i64>,
    usual_ns: i64,
    /// How much later than usual the last pictures came.
    lateness: VecDeque<i64>,
    /// Since the last correction: how long before its display frame each picture usually arrives,
    /// and how long before it the last ones did.
    early: Vec<i64>,
    last_early: VecDeque<i64>,
    corrected_ns: Option<i64>,
    /// The last shown picture's stamp, how many vsyncs it was after the one before, and display
    /// frames since.
    last_stamp: Option<i64>,
    last_step: i64,
    frames_since: u32,
    /// Consecutive display frames with more than one picture waiting.
    behind_frames: u32,
    /// Pictures skipped because a newer one was due; reset by the reader.
    pub skipped: u32,
}

impl<T> Default for Pictures<T> {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
            arrivals: VecDeque::new(),
            usual_ns: 0,
            lateness: VecDeque::new(),
            early: Vec::new(),
            last_early: VecDeque::new(),
            corrected_ns: None,
            last_stamp: None,
            last_step: 0,
            frames_since: 0,
            behind_frames: 0,
            skipped: 0,
        }
    }
}

impl<T> Pictures<T> {
    /// A picture stamped `stamp_ns` finished decoding and arrived at `now_ns`.
    pub fn arrived(&mut self, stamp_ns: i64, now_ns: i64, picture: T) {
        let delay = now_ns - stamp_ns;
        if !self.arrivals.is_empty() && (delay - self.usual_ns).abs() > OTHER_CLOCK_NS {
            self.arrivals.clear();
            self.lateness.clear();
            self.forget_early();
            self.last_stamp = None;
        }
        if self.arrivals.len() >= ENOUGH {
            self.lateness.push_back(delay - self.usual_ns);
            if self.lateness.len() > SPREAD_OVER {
                self.lateness.pop_front();
            }
        }
        self.arrivals.push_back(delay);
        if self.arrivals.len() > USUAL_OVER {
            self.arrivals.pop_front();
        }
        self.usual_ns = quantile(self.arrivals.iter().copied(), 0.5).unwrap_or(delay);
        self.waiting.push_back((stamp_ns, now_ns, picture));
        // One more than the backlog: the render loop takes one right after.
        while self.waiting.len() > MAX_BACKLOG + 1 {
            self.waiting.pop_front();
            self.skipped += 1;
        }
    }

    /// Forgets the waiting pictures (their decoder is gone).
    pub fn clear(&mut self) {
        self.waiting.clear();
    }

    /// Whether the display frame starting now should wait up to [`wait_ns`] for its picture: it
    /// is not here, but the stream is running and gave the last display frame its own.
    pub fn worth_waiting(&self) -> bool {
        self.waiting.is_empty() && self.last_stamp.is_some() && self.frames_since == 0 && self.last_step == 1
    }

    /// The picture for the display frame starting at `now_ns`, if a new one is here: the oldest
    /// not yet shown, except those whose own display frame has passed while a newer one waits.
    /// `period_ns` is the display frame period, which SteamVR's vsync is locked to.
    ///
    /// Skipping a late picture at once costs one repeated and one skipped frame per hiccup and
    /// puts the stream back in step. Showing every picture in turn instead kept all that
    /// followed a frame (11 ms) late until the backlog had stood for [`CATCH_UP_AFTER`] frames:
    /// in a Beat Saber session, at least one picture in twenty in a quarter of the time.
    pub fn next(&mut self, now_ns: i64, period_ns: i64) -> Option<T> {
        self.frames_since = self.frames_since.saturating_add(1);
        while self.waiting.len() > 1 && self.frames_late(self.waiting[0].0, now_ns, period_ns) > 0 {
            self.waiting.pop_front();
            self.skipped += 1;
        }
        // A backlog that is not late still adds a frame of latency per waiting picture, and
        // never drains by itself (one in, one out per frame); if it stands, skip one.
        if self.waiting.len() > 1 {
            self.behind_frames += 1;
            if self.behind_frames > CATCH_UP_AFTER {
                self.waiting.pop_front();
                self.skipped += 1;
                self.behind_frames = 0;
            }
        } else {
            self.behind_frames = 0;
        }
        let (stamp, arrived, picture) = self.waiting.pop_front()?;
        if period_ns > 0 {
            if self.arrivals.len() >= ENOUGH {
                self.early.push((now_ns - stamp - self.usual_ns).rem_euclid(period_ns));
                self.last_early.push_back(now_ns - arrived);
                if self.last_early.len() > SHORT_OVER {
                    self.last_early.pop_front();
                }
            }
            self.last_step = self.last_stamp.map_or(0, |last| (stamp - last + period_ns / 2).div_euclid(period_ns));
        }
        self.last_stamp = Some(stamp);
        self.frames_since = 0;
        Some(picture)
    }

    /// How many display frames before the one starting at `now_ns` a picture should have been
    /// shown, going by when it would usually have arrived.
    fn frames_late(&self, stamp_ns: i64, now_ns: i64, period_ns: i64) -> i64 {
        if self.arrivals.len() < ENOUGH || period_ns <= 0 {
            return 0;
        }
        (now_ns - stamp_ns - self.usual_ns).div_euclid(period_ns)
    }

    /// How long before their display frame pictures should arrive: long enough for 99 in 100.
    /// Those later than any margin would cover (a stall somewhere) do not count, as they come
    /// too late with a long margin as well.
    pub fn margin_ns(&self, period_ns: i64) -> i64 {
        let coverable = self.lateness.iter().copied().filter(|l| l < MARGIN_NS.end());
        let spread = if self.lateness.len() < SPREAD_OVER / 3 { None } else { quantile(coverable, 0.99) };
        let margin = spread.map_or(*MARGIN_NS.end(), |s| (s + RESERVE_NS).clamp(*MARGIN_NS.start(), *MARGIN_NS.end()));
        // At 207 Hz a display frame is 4.8 ms: 6 ms before one is 1.2 ms before the last.
        margin.min(period_ns * 7 / 10)
    }

    /// Asked every display frame: how to shift SteamVR's vsync, every few seconds and as soon as
    /// pictures run short of margin.
    pub fn correction(&mut self, now_ns: i64, period_ns: i64) -> Option<Correction> {
        let since = now_ns - *self.corrected_ns.get_or_insert(now_ns);
        if since < SETTLE_NS || period_ns <= 0 {
            // What arrives while the last shift takes effect says nothing about the next.
            self.forget_early();
            return None;
        }
        let margin_ns = self.margin_ns(period_ns);
        // The phase is circular: 0.5 ms and 10.6 ms early (at 11.1) are next to each other, so
        // it is the distance to the margin, the short way round, that counts.
        let off = |e: &i64| (e - margin_ns + period_ns / 2).rem_euclid(period_ns) - period_ns / 2;
        let punctual = self.last_early.iter().map(off).max().filter(|_| self.last_early.len() == SHORT_OVER);
        let short = punctual.map(|o| o - PUNCTUAL_LEAD_NS).filter(|o| *o < -margin_ns / 3);
        let (error, shift_ns) = match short {
            Some(short) => (short, short),
            None if since < CORRECT_EVERY_NS || self.early.len() < 20 => return None,
            None => {
                let error = quantile(self.early.iter().map(off), 0.5)?;
                // Half of it at a time: the headset's runtime adjusts its timing as well.
                (error, error / 2)
            }
        };
        self.corrected_ns = Some(now_ns);
        self.forget_early();
        Some(Correction { early_ns: margin_ns + error, margin_ns, shift_ns })
    }

    fn forget_early(&mut self) {
        self.early.clear();
        self.last_early.clear();
    }
}

fn quantile(values: impl Iterator<Item = i64>, q: f64) -> Option<i64> {
    let mut v: Vec<i64> = values.collect();
    if v.is_empty() {
        return None;
    }
    let i = ((v.len() - 1) as f64 * q).round() as usize;
    Some(*v.select_nth_unstable(i).1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: f64 = 1e6;
    /// 90 Hz.
    const PERIOD: f64 = 11.111 * MS;
    /// Stamp to usual arrival, in clocks that are 25 s apart.
    const DELAY: f64 = -25_000.0 * MS;

    /// Small deterministic noise source.
    struct Noise(u64);
    impl Noise {
        /// Uniform in 0..1.
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as f64 / (1u64 << 31) as f64
        }
        /// Roughly normal, sd 1.
        fn normal(&mut self) -> f64 {
            (0..12).map(|_| self.uniform()).sum::<f64>() - 6.0
        }
    }

    #[derive(Default, Debug)]
    struct Shown {
        /// Per new picture: display frame, and how long after its usual arrival it was taken.
        ages_ms: Vec<(usize, f64)>,
        repeats: Vec<usize>,
        waits: usize,
        margin_ms: f64,
    }

    /// Runs `frames` display frames of a stream whose pictures come `late(n, noise)` ms after
    /// their usual time, the way the render loop and SteamVR's driver do.
    fn stream(frames: usize, phase_ms: f64, late: impl FnMut(usize, &mut Noise) -> f64) -> Shown {
        stream_at(PERIOD, frames, phase_ms, late)
    }

    fn stream_at(period: f64, frames: usize, phase_ms: f64, late: impl FnMut(usize, &mut Noise) -> f64) -> Shown {
        stream_paced(period, period, frames, phase_ms, late)
    }

    /// `pc_period`: SteamVR's, which should be the display's (`period`).
    fn stream_paced(
        period: f64,
        pc_period: f64,
        frames: usize,
        phase_ms: f64,
        mut late: impl FnMut(usize, &mut Noise) -> f64,
    ) -> Shown {
        let mut pictures = Pictures::default();
        let mut noise = Noise(7);
        let mut out = Shown::default();
        // The driver spreads a shift over vsyncs, 0.1 ms each.
        let (mut shift, mut pending_shift) = (0.0f64, 0.0f64);
        let (mut made, mut on_the_way) = (0usize, VecDeque::<(f64, f64)>::new());
        for frame in 0..frames {
            let woke = frame as f64 * period + phase_ms * MS + 0.1 * MS * noise.normal();
            while (made as f64) * pc_period <= woke + period {
                let step = pending_shift.clamp(-0.1 * MS, 0.1 * MS);
                (shift, pending_shift) = (shift + step, pending_shift - step);
                let usual = made as f64 * pc_period + shift;
                let at = usual + late(made, &mut noise) * MS;
                // Pictures leave the decoder in order.
                let at = on_the_way.back().map_or(at, |b| at.max(b.0 + 0.5 * MS));
                on_the_way.push_back((at, usual - DELAY));
                made += 1;
            }
            let mut now = woke;
            for waited in [false, true] {
                if waited {
                    if !pictures.worth_waiting() {
                        break;
                    }
                    out.waits += 1;
                    now = on_the_way.front().map_or(f64::MAX, |p| p.0).clamp(woke, woke + wait_ns(period as i64) as f64);
                }
                while on_the_way.front().is_some_and(|p| p.0 <= now) {
                    let (at, stamp) = on_the_way.pop_front().unwrap();
                    pictures.arrived(stamp as i64, at as i64, stamp);
                }
            }
            match pictures.next(now as i64, period as i64) {
                Some(stamp) => out.ages_ms.push((frame, (woke - stamp - DELAY) / MS)),
                None => out.repeats.push(frame),
            }
            if let Some(c) = pictures.correction(now as i64, period as i64) {
                pending_shift += c.shift_ns as f64;
            }
        }
        out.margin_ms = pictures.margin_ns(period as i64) as f64 / MS;
        out
    }

    /// Mean age, and pictures shown a frame or more late, from display frame `from` on.
    fn settled(s: &Shown, from: usize) -> (f64, usize) {
        let ages: Vec<f64> = s.ages_ms.iter().filter(|(f, _)| *f >= from).map(|a| a.1).collect();
        let mean = ages.iter().sum::<f64>() / ages.len() as f64;
        (mean, ages.iter().filter(|a| **a > 9.5).count())
    }

    #[test]
    fn punctual_pictures_get_a_short_margin() {
        // Wherever in the display frame the stream starts out.
        for phase in [0.2, 3.0, 7.0, 10.9] {
            let s = stream(5400, phase, |_, n| 0.6 * n.normal());
            let (age, late) = settled(&s, 2700);
            assert!((s.margin_ms - 3.0).abs() < 0.01, "{phase}: margin {}", s.margin_ms);
            assert!((age - 3.0).abs() < 0.3, "{phase}: taken {age} ms after arriving");
            assert_eq!(late, 0, "{phase}");
            assert!(s.repeats.iter().all(|f| *f < 900), "{phase}: {:?}", s.repeats);
        }
    }

    #[test]
    fn works_at_any_refresh_rate() {
        for hz in [72.0, 80.0, 120.0, 207.0] {
            let period = 1000.0 / hz;
            let s = stream_at(period * MS, 5400, 1.0, |_, n| 0.4 * n.normal());
            let ages: Vec<f64> = s.ages_ms.iter().filter(|a| a.0 >= 2700).map(|a| a.1).collect();
            let mean = ages.iter().sum::<f64>() / ages.len() as f64;
            assert!((mean - 3.0).abs() < 0.3, "{hz} Hz: taken {mean} ms after arriving");
            assert!(ages.iter().all(|a| *a < 3.0 + 0.8 * period), "{hz} Hz: a frame late");
            assert!(s.repeats.iter().all(|f| *f < 1800), "{hz} Hz: {:?}", s.repeats);
        }
    }

    /// What [`DisplayPeriod`] measures for a display of `real_hz` called `nominal_hz`, whose app
    /// skips the display frames `skipped` says.
    fn measured_hz(real_hz: f64, nominal_hz: f64, skipped: impl Fn(usize) -> bool) -> Vec<f64> {
        let mut period = DisplayPeriod::default();
        let mut noise = Noise(3);
        (0..4000)
            .filter(|i| !skipped(*i))
            .filter_map(|i| {
                let shown = i as f64 * 1e9 / real_hz + 0.05 * MS * noise.normal();
                period.frame(shown as i64, (1e9 / nominal_hz) as i64)
            })
            .map(|ns| 1e9 / ns as f64)
            .collect()
    }

    #[test]
    fn measures_a_display_that_is_not_as_fast_as_it_claims() {
        // A Quest 2, by its own count of display frames; then exact, and too fast.
        for (real, nominal) in [(79.8, 80.0), (89.8, 90.0), (119.7, 120.0), (90.0, 90.0), (207.0, 207.0), (73.0, 72.0)] {
            for skipped in [(|_| false) as fn(usize) -> bool, |i| i % 7 == 0, |i| i % 500 < 9, |i| i % 900 < 60] {
                let hz = measured_hz(real, nominal, skipped);
                assert!(hz.len() > 3, "{real} Hz: {hz:?}");
                assert!(hz.iter().all(|h| (h - real).abs() < 0.02), "{real} Hz: {hz:?}");
            }
        }
    }

    #[test]
    fn measures_a_new_refresh_rate_from_scratch() {
        let mut period = DisplayPeriod::default();
        let (mut shown, mut measured) = (0, Vec::new());
        for (real, nominal) in [(8_354_000, 8_333_333), (12_531_000, 12_500_000), (8_354_000, 8_333_333)] {
            // Two and a half measurements, so the switch comes in the middle of one.
            for _ in 0..7_500_000_000 / real {
                shown += real;
                measured.extend(period.frame(shown, nominal).map(|m| (m, real)));
            }
        }
        assert_eq!(measured.len(), 6, "{measured:?}");
        assert!(measured.iter().all(|(m, real)| m == real), "{measured:?}");
    }

    #[test]
    fn a_quest_2_gets_every_picture_once_it_is_paced_to_its_real_rate() {
        for (real, nominal) in [(79.8, 80.0), (89.8, 90.0), (119.7, 120.0)] {
            let pc = measured_hz(real, nominal, |_| false)[0];
            let irregular = |pc_hz: f64| {
                let s = stream_paced(1e9 / real, 1e9 / pc_hz, 9000, 5.0, |_, n| 0.6 * n.normal());
                s.repeats.iter().filter(|f| **f >= 900).count()
            };
            assert!(irregular(pc) <= 2, "{real} Hz paced to {pc}: {}", irregular(pc));
            // The rate it was paced to before: one period too many counted in 3 s.
            let miscounted = real * (3.0 * nominal + 1.0) / (3.0 * nominal);
            assert!(irregular(miscounted) > 20, "{real} Hz paced to {miscounted}: {}", irregular(miscounted));
        }
    }

    #[test]
    fn erratic_pictures_get_a_long_margin() {
        let s = stream(5400, 5.0, |_, n| 2.4 * n.normal());
        assert!(s.margin_ms > 5.0, "margin {}", s.margin_ms);
        let (age, late) = settled(&s, 2700);
        assert!((5.0..6.8).contains(&age), "{age}");
        // Hardly more than the fixed 6 ms this replaces would miss.
        let missed = s.repeats.iter().filter(|f| **f >= 2700).count();
        assert!(missed < 27 && late < 54, "{missed} repeats and {late} late pictures of 2700");
    }

    #[test]
    fn waits_for_a_picture_that_is_a_little_late() {
        // One in 300 comes 3.8 ms late: more than the 3 ms margin, but within the wait.
        let s = stream(5400, 5.0, |i, n| 0.15 * n.normal() + if i % 300 == 0 { 3.8 } else { 0.0 });
        assert!(s.waits > 5, "{} waits", s.waits);
        assert!(s.repeats.iter().all(|f| *f < 1200), "{:?}", s.repeats);
    }

    #[test]
    fn back_in_step_right_after_a_stall() {
        // The encoder stands still for 15 ms and catches up by 2.5 ms per picture, every 300.
        let stall = |i: usize| match i % 300 {
            0 => 9.0,
            k @ 1..=7 => 17.5 - 2.5 * k as f64,
            _ => 0.0,
        };
        let s = stream(6000, 5.0, |i, n| 0.4 * n.normal() + stall(i));
        // Late pictures are shown while the stall lasts (they are the newest there are), and
        // none once pictures come on time again.
        let after: Vec<_> = s.ages_ms.iter().filter(|(f, a)| *f > 1200 && *a > 9.5 && (12..290).contains(&(f % 300))).collect();
        assert!(after.is_empty(), "{after:?}");
        let per_stall = s.repeats.iter().filter(|f| **f >= 1200).count() as f64 / 16.0;
        assert!(per_stall <= 2.5, "{per_stall} repeats per stall");
    }

    #[test]
    fn follows_a_change_in_decode_time() {
        // Two milliseconds more from one picture to the next, and back later.
        let s = stream(7200, 5.0, |i, n| 0.5 * n.normal() + if (2700..5000).contains(&i) { 2.0 } else { 0.0 });
        let (_, late) = settled(&s, 1200);
        assert_eq!(late, 0);
        assert!(s.repeats.iter().filter(|f| **f > 1200).count() <= 1, "{:?}", s.repeats);
        // Settled again at both levels: 2 ms later while it lasts, by the same margin after.
        let mean = |a: usize, b: usize| {
            let v: Vec<f64> = s.ages_ms.iter().filter(|(f, _)| (a..b).contains(f)).map(|x| x.1).collect();
            v.iter().sum::<f64>() / v.len() as f64
        };
        assert!((mean(4300, 4900) - 5.0).abs() < 0.5, "{}", mean(4300, 4900));
        assert!((mean(6600, 7200) - 3.0).abs() < 0.5, "{}", mean(6600, 7200));
    }

    #[test]
    fn sudden_changes_cost_next_to_nothing() {
        // The hardest one seen: from an almost black menu to a full picture, over and over.
        let s = stream(9000, 5.0, |i, n| 0.6 * n.normal() + if i / 900 % 2 == 1 { 2.6 } else { 0.0 });
        let irregular = s.repeats.iter().filter(|f| **f > 900).count();
        assert!(irregular <= 4, "{irregular} repeats in 9 changes: {:?}", s.repeats);
        assert!(s.margin_ms < 4.5, "margin {}", s.margin_ms);
    }

    #[test]
    fn stalls_are_not_taken_for_a_change() {
        // A PC busy with something else for 7 s: again and again pictures come late and in
        // lumps, half of them by more than 1.5 ms, with punctual ones in between.
        let mut left = 0.0;
        let s = stream(5400, 5.0, move |i, n| {
            if (2700..3330).contains(&i) && n.uniform() < 0.12 {
                left = 4.0 + 14.0 * n.uniform();
            }
            left = f64::max(left - 2.5, 0.0);
            left + 0.4 * n.normal()
        });
        // Moving the vsync does not help against that, and would leave every picture waiting
        // longer than the longest margin once the PC has calmed down.
        let after: Vec<f64> = s.ages_ms.iter().filter(|(f, _)| (3345..3420).contains(f)).map(|a| a.1).collect();
        let mean = after.iter().sum::<f64>() / after.len() as f64;
        assert!(mean < 6.3, "taken {mean} ms after arriving");
    }

    #[test]
    fn does_not_wait_for_a_stream_that_stopped_or_runs_at_half_rate() {
        let period = PERIOD as i64;
        let mut p = Pictures::default();
        assert!(!p.worth_waiting(), "nothing shown yet");
        for i in 0..20 {
            p.arrived(i * period, i * period, i);
            assert_eq!(p.next(i * period + 3_000_000, period), Some(i));
        }
        assert!(p.worth_waiting());
        assert_eq!(p.next(20 * period + 3_000_000, period), None);
        assert!(!p.worth_waiting(), "the last display frame got none either");
        for i in (22..40).step_by(2) {
            p.arrived(i * period, i * period, i);
            assert_eq!(p.next(i * period + 3_000_000, period), Some(i));
        }
        assert!(!p.worth_waiting(), "one picture every other vsync");
    }

    #[test]
    fn starts_over_with_another_clock() {
        let period = PERIOD as i64;
        let mut p = Pictures::default();
        for (clock, from) in [(0i64, 0i64), (-3_600_000_000_000, 400), (5_000_000_000, 800)] {
            for i in from..from + 400 {
                p.arrived(i * period + clock, i * period, i);
                assert_eq!(p.next(i * period + 3_000_000, period), Some(i), "{clock} {i}");
            }
        }
        assert_eq!(p.skipped, 0);
    }
}
