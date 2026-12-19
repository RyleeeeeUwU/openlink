//! Adaptive bitrate and the error correction's share, decided once a second from what the
//! headset reports.
//!
//! Wi-Fi does not say how much it can carry; it shows it by losing datagrams and by queueing
//! them (the network stage of the latency grows before anything is lost). So the bitrate
//! backs off on either sign and creeps back up after a few clean seconds, up to the bitrate
//! setting. The parity the video carries ([`openlink_protocol::fec`]) follows the datagram
//! loss: a few percent on a clean link, so an occasional lost datagram costs nothing, and
//! more while the link is losing, so a loss is rebuilt on the headset instead of costing a
//! frozen picture until the next IDR.

use std::collections::VecDeque;

/// Parity, in percent of a frame's datagrams, on a clean link and at most.
pub const FEC_BASE_PERCENT: u8 = 10;
pub const FEC_MAX_PERCENT: u8 = 40;
/// Least parity for an IDR while error correction is on. It is the largest frame and the one
/// that ends a freeze: over USB about half of them were lost too, each adding two frames.
const FEC_IDR_PERCENT: u8 = 25;

/// The lowest bitrate adaptation goes to, as a fraction of the setting: below this the
/// picture is worse than an occasional loss.
const FLOOR_FRACTION: f64 = 0.25;
/// Clean seconds before the bitrate goes up again, and by how much a second.
const CLEAN_BEFORE_RAISE: u32 = 3;
const RAISE: f64 = 1.05;
/// Cuts: a frame lost for good (the picture froze until an IDR), and congestion (datagrams
/// lost but rebuilt, or the network stage growing).
const CUT_LOSS: f64 = 0.75;
const CUT_CONGESTION: f64 = 0.9;
/// Datagram loss that counts as congestion, even if the parity rebuilt every frame.
const CONGESTED_LOSS: f64 = 0.03;
/// How long the network stage's baseline (its lowest recent median) reaches back.
const BASELINE_SECONDS: usize = 20;

/// One second of the headset's video, as differences of its counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct Second {
    /// Frames that arrived complete (rebuilt ones included).
    pub frames: u64,
    /// Frames that could not be rebuilt.
    pub lost_frames: u64,
    /// Data shards (datagrams) and how many of them were missing.
    pub shards: u64,
    pub shards_lost: u64,
    /// Median time from a frame starting to go out to it being complete on the headset.
    pub network_ms: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct Abr {
    bitrate_bps: u64,
    fec_percent: u8,
    /// Datagram loss, smoothed: rises at once, falls slowly.
    loss: f64,
    clean_seconds: u32,
    network: VecDeque<f32>,
}

impl Abr {
    pub fn new(max_bps: u64) -> Self {
        Self { bitrate_bps: max_bps, fec_percent: FEC_BASE_PERCENT, loss: 0.0, clean_seconds: 0, network: VecDeque::new() }
    }

    pub fn bitrate_bps(&self) -> u64 {
        self.bitrate_bps
    }

    pub fn fec_percent(&self) -> u8 {
        self.fec_percent
    }

    /// Parity for an IDR.
    pub fn idr_fec_percent(&self) -> u8 {
        if self.fec_percent == 0 { 0 } else { self.fec_percent.max(FEC_IDR_PERCENT) }
    }

    /// Takes a second's report. `max_bps` is the bitrate setting; `adaptive` and `fec` the
    /// settings that turn each half on.
    pub fn update(&mut self, s: Second, max_bps: u64, adaptive: bool, fec: bool) {
        let loss = if s.shards > 0 { s.shards_lost as f64 / s.shards as f64 } else { 0.0 };
        self.loss = if loss > self.loss { loss } else { self.loss * 0.8 + loss * 0.2 };
        self.fec_percent = if fec {
            // Three times the loss covers the bursts Wi-Fi loses datagrams in.
            (FEC_BASE_PERCENT as f64 + self.loss * 300.0).round().min(FEC_MAX_PERCENT as f64) as u8
        } else {
            0
        };

        let congested_network = s.network_ms.is_some_and(|ms| {
            let baseline = self.network.iter().copied().fold(f32::INFINITY, f32::min);
            baseline.is_finite() && ms > baseline + (baseline * 0.5).max(5.0)
        });
        if let Some(ms) = s.network_ms {
            self.network.push_back(ms);
            if self.network.len() > BASELINE_SECONDS {
                self.network.pop_front();
            }
        }

        if !adaptive {
            self.bitrate_bps = max_bps;
            self.clean_seconds = 0;
            return;
        }
        let floor = (max_bps as f64 * FLOOR_FRACTION) as u64;
        let factor = if s.lost_frames > 0 {
            Some(CUT_LOSS)
        } else if loss > CONGESTED_LOSS || congested_network {
            Some(CUT_CONGESTION)
        } else {
            None
        };
        let bitrate = match factor {
            Some(f) => {
                self.clean_seconds = 0;
                (self.bitrate_bps as f64 * f) as u64
            }
            None if s.frames == 0 => self.bitrate_bps,
            None => {
                self.clean_seconds += 1;
                if self.clean_seconds >= CLEAN_BEFORE_RAISE {
                    (self.bitrate_bps as f64 * RAISE) as u64
                } else {
                    self.bitrate_bps
                }
            }
        };
        self.bitrate_bps = bitrate.clamp(floor.min(max_bps), max_bps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u64 = 200_000_000;

    fn clean() -> Second {
        Second { frames: 90, shards: 9000, network_ms: Some(3.0), ..Default::default() }
    }

    #[test]
    fn a_clean_link_keeps_the_setting_and_little_parity() {
        let mut a = Abr::new(MAX);
        for _ in 0..10 {
            a.update(clean(), MAX, true, true);
        }
        assert_eq!(a.bitrate_bps(), MAX);
        assert_eq!(a.fec_percent(), FEC_BASE_PERCENT);
        assert_eq!(a.idr_fec_percent(), FEC_IDR_PERCENT);
    }

    #[test]
    fn losses_cut_then_it_recovers() {
        let mut a = Abr::new(MAX);
        a.update(Second { lost_frames: 2, shards_lost: 400, ..clean() }, MAX, true, true);
        assert_eq!(a.bitrate_bps(), 150_000_000);
        assert!(a.fec_percent() > 15, "{}", a.fec_percent());
        for _ in 0..60 {
            a.update(clean(), MAX, true, true);
        }
        assert_eq!(a.bitrate_bps(), MAX);
        assert!(a.fec_percent() <= FEC_BASE_PERCENT + 1, "{}", a.fec_percent());
    }

    #[test]
    fn never_below_the_floor() {
        let mut a = Abr::new(MAX);
        for _ in 0..50 {
            a.update(Second { lost_frames: 5, ..clean() }, MAX, true, true);
        }
        assert_eq!(a.bitrate_bps(), 50_000_000);
    }

    #[test]
    fn queueing_cuts_before_anything_is_lost() {
        let mut a = Abr::new(MAX);
        for _ in 0..5 {
            a.update(clean(), MAX, true, true);
        }
        a.update(Second { network_ms: Some(12.0), ..clean() }, MAX, true, true);
        assert_eq!(a.bitrate_bps(), 180_000_000);
    }

    #[test]
    fn settings_turn_each_half_off() {
        let mut a = Abr::new(MAX);
        a.update(Second { lost_frames: 2, shards_lost: 400, ..clean() }, MAX, false, false);
        assert_eq!(a.bitrate_bps(), MAX);
        assert_eq!(a.fec_percent(), 0);
        assert_eq!(a.idr_fec_percent(), 0);
    }

    #[test]
    fn a_lower_setting_applies_at_once() {
        let mut a = Abr::new(MAX);
        a.update(clean(), 100_000_000, true, true);
        assert_eq!(a.bitrate_bps(), 100_000_000);
    }
}
