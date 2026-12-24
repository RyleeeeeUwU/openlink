//! Figures for the statistics window, from every stage of the stream: SteamVR and the game
//! (reported by the driver), the encoder (video thread), the network and the headset's
//! decoder and display (reported by the headset). Each is refreshed about once a second by
//! the thread that measures it; the session also records one row of [`History`] a second,
//! for the window's graphs.

use openlink_protocol::{DriverStats, HeadsetVideoStats};
use std::collections::VecDeque;
use std::time::Instant;

/// How many seconds the graphs reach back.
pub const HISTORY_SECONDS: usize = 120;

#[derive(Debug, Default)]
pub struct Stats {
    pub encoder: Option<EncoderStats>,
    /// The GPU that encodes, once the video pipeline exists.
    pub gpu: Option<GpuInfo>,
    pub driver: Option<(Instant, DriverStats)>,
    pub latency: Option<LatencyStats>,
    pub headset: Option<HeadsetRates>,
    pub history: History,
}

impl Stats {
    /// What a session gathered; the encoder's GPU and the driver are not the headset's, so
    /// they stay.
    pub fn headset_gone(&mut self) {
        self.latency = None;
        self.headset = None;
    }

    /// The driver's report, if it is recent (the driver sends one a second while SteamVR runs).
    pub fn driver(&self) -> Option<&DriverStats> {
        self.driver.as_ref().filter(|(t, _)| t.elapsed().as_secs() < 3).map(|(_, s)| s)
    }

    /// The encoder's report, if it is recent (none come while SteamVR presents nothing).
    pub fn encoder(&self) -> Option<&EncoderStats> {
        self.encoder.as_ref().filter(|e| e.at.elapsed().as_secs() < 3)
    }

    /// Appends a second to the graphs from the latest figures.
    pub fn record(&mut self) {
        let driver = self.driver().copied();
        let game = driver.and_then(|d| d.game).filter(|g| g.game_gpu_ms > 0.0 || g.game_frame_interval_ms > 0.0);
        let encoder = self.encoder().cloned();
        let row = Row {
            game_fps: driver.map(|d| d.new_frames_per_s),
            game_gpu_ms: game.map(|g| g.game_gpu_ms),
            game_frame_ms: game.map(|g| g.game_frame_interval_ms),
            encode_ms: encoder.as_ref().map(|e| e.convert_ms + e.encode_ms),
            mbps: encoder.as_ref().map(|e| e.mbps),
            target_mbps: encoder.as_ref().map(|e| e.target_mbps),
            network_ms: self.latency.as_ref().map(|l| l.network_ms),
            decode_ms: self.latency.as_ref().map(|l| l.decode_ms + l.decoder_wait_ms),
            photon_ms: self.latency.as_ref().map(|l| l.total_ms),
            displayed_fps: self.headset.as_ref().map(|h| h.displayed_per_s),
            lost_per_s: self.headset.as_ref().map(|h| h.lost_per_s + h.dropped_per_s + h.overflow_per_s),
            shard_loss_percent: self.headset.as_ref().map(|h| h.shard_loss_percent),
        };
        let rows = &mut self.history.rows;
        rows.push_back(row);
        while rows.len() > HISTORY_SECONDS {
            rows.pop_front();
        }
    }
}

#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub name: String,
    /// Encoded picture, both eyes side by side.
    pub width: u32,
    pub height: u32,
    pub quantization_map: bool,
}

/// The encoder over the last second.
#[derive(Debug, Clone)]
pub struct EncoderStats {
    pub at: Instant,
    pub fps: f32,
    pub mbps: f32,
    /// The bitrate asked of the encoder: the setting, or less while adaptive bitrate has
    /// backed off.
    pub target_mbps: f32,
    /// The setting (the most adaptive bitrate goes to).
    pub max_mbps: f32,
    /// Parity sent with each frame, in percent of its datagrams (0: error correction off).
    pub fec_percent: u8,
    pub kb_per_frame: f32,
    /// Largest frame, and how many IDRs went out (each is several times a normal frame).
    pub max_kb: f32,
    pub idrs: u32,
    /// Waiting for SteamVR (and the game under it) to finish rendering each frame, before it
    /// can be converted (Windows; 0 on Linux, where the convert includes it): average and worst.
    pub wait_ms: f32,
    pub wait_max_ms: f32,
    /// Copy/convert of SteamVR's picture to the encoder's format, and the encode itself:
    /// average and worst frame.
    pub convert_ms: f32,
    pub convert_max_ms: f32,
    pub encode_ms: f32,
    pub encode_max_ms: f32,
    /// Frames SteamVR presented while the encoder was still busy (only the newest is encoded).
    pub skipped: u32,
    /// Frames a second that motion smoothing made up for ones the game missed.
    pub synthesized_fps: f32,
    /// Frames the network sender was still busy with when the next was ready.
    pub send_errors: u32,
}

/// Where the time from SteamVR's present to photons on the headset goes: medians over the
/// last second of frames, as the headset reported them.
#[derive(Debug, Clone, Copy, Default)]
pub struct LatencyStats {
    pub frames: usize,
    pub total_ms: f32,
    pub total_p95_ms: f32,
    /// Present to the frame starting to go out: convert, encode, and waiting for the sender. To
    /// the end of the encode if it goes out during it.
    pub pc_ms: f32,
    /// From then to the frame complete on the headset: pacing its datagrams onto the network,
    /// the network, and the headset's network stack.
    pub network_ms: f32,
    pub decoder_wait_ms: f32,
    pub decode_ms: f32,
    /// Decoded to photons: waiting for the headset's display and showing the picture.
    pub display_ms: f32,
}

/// The headset's side of the video over the last second.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeadsetRates {
    /// The headset's counters at the last report, for the next difference.
    pub last: HeadsetVideoStats,
    pub at: Option<Instant>,
    pub received_per_s: f32,
    /// Frames that arrived incomplete (datagrams lost on the network).
    pub lost_per_s: f32,
    /// Complete frames thrown away while waiting for the IDR after a loss.
    pub dropped_per_s: f32,
    /// Frames dropped because the decoder fell behind.
    pub overflow_per_s: f32,
    /// New pictures that reached the display.
    pub displayed_per_s: f32,
    /// IDRs the headset asked for (each after a loss).
    pub idr_requests_per_s: f32,
    /// Datagrams lost on the network, in percent (rebuilt from parity or not).
    pub shard_loss_percent: f32,
    /// Frames that lost datagrams and were rebuilt from parity.
    pub recovered_per_s: f32,
}

#[derive(Debug, Default)]
pub struct History {
    pub rows: VecDeque<Row>,
}

/// One second of the graphs; `None` where that stage reported nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct Row {
    pub game_fps: Option<f32>,
    pub game_gpu_ms: Option<f32>,
    pub game_frame_ms: Option<f32>,
    pub encode_ms: Option<f32>,
    pub mbps: Option<f32>,
    pub target_mbps: Option<f32>,
    pub network_ms: Option<f32>,
    pub decode_ms: Option<f32>,
    pub photon_ms: Option<f32>,
    pub displayed_fps: Option<f32>,
    pub lost_per_s: Option<f32>,
    pub shard_loss_percent: Option<f32>,
}

/// Median and 95th percentile of `v` (sorted in place); `None` if empty.
pub fn median_p95(v: &mut [f32]) -> Option<(f32, f32)> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f32::total_cmp);
    Some((v[v.len() / 2], v[(v.len() - 1) * 95 / 100]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_and_p95() {
        let mut v: Vec<f32> = (1..=100).rev().map(|v| v as f32).collect();
        assert_eq!(median_p95(&mut v), Some((51.0, 95.0)));
        assert_eq!(median_p95(&mut []), None);
    }

    #[test]
    fn history_keeps_the_last_seconds() {
        let mut s = Stats::default();
        for _ in 0..HISTORY_SECONDS + 10 {
            s.record();
        }
        assert_eq!(s.history.rows.len(), HISTORY_SECONDS);
    }
}
