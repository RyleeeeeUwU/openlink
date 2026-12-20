//! What the driver tells the desktop app's statistics window: the compositor's presents and
//! the frames it streamed (from [`direct_mode`]), and SteamVR's own frame timing, the numbers
//! behind its frame timing graph (`IVRServerDriverHost::GetFrameTimings`).
//!
//! The link thread calls [`Sampler::poll`] often; it reads SteamVR's timing four times a
//! second (its history is short) and returns a report once a second.

use crate::direct_mode::{self, Counters};
use crate::host::host;
use crate::ovr::{
    Compositor_FrameTiming, VRCompositor_ReprojectionAsync, VRCompositor_ReprojectionMotion,
    VRCompositor_ReprojectionReason_Cpu, VRCompositor_ReprojectionReason_Gpu,
};
use openlink_protocol::{DriverStats, GameTiming};
use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_secs(1);
const TIMING_EVERY: Duration = Duration::from_millis(250);

/// How SteamVR's frame timing is asked for: `m_nSize` and frames per call. The current struct
/// with a history of frames first; then one frame at a time, also with the size of the struct
/// before its last two fields were added, in case this SteamVR only knows that one.
const MODES: [(u32, usize); 3] = [(184, 64), (184, 1), (176, 1)];

#[derive(Default)]
pub struct Sampler {
    last_report: Option<(Instant, Counters)>,
    last_timing: Option<Instant>,
    /// Index into [`MODES`] of the one SteamVR last answered.
    mode: Option<usize>,
    /// Newest frame already counted.
    last_frame: u32,
    acc: Accumulator,
}

#[derive(Default)]
struct Accumulator {
    frames: u32,
    game_gpu: f64,
    interval: f64,
    latency: f64,
    latency_frames: u32,
    compositor_gpu: f64,
    compositor_cpu: f64,
    reprojected: u32,
}

impl Sampler {
    pub fn poll(&mut self) -> Option<DriverStats> {
        let now = Instant::now();
        if self.last_timing.is_none_or(|t| now - t >= TIMING_EVERY) {
            self.last_timing = Some(now);
            self.read_timing();
        }
        let counters = direct_mode::counters();
        let Some((since, last)) = self.last_report else {
            self.last_report = Some((now, counters));
            return None;
        };
        if now - since < REPORT_EVERY {
            return None;
        }
        self.last_report = Some((now, counters));
        let secs = (now - since).as_secs_f32();
        let rate = |a: u64, b: u64| a.saturating_sub(b) as f32 / secs;
        let (pacing_compositor, throttle, motion_smoothing) = direct_mode::pacing();
        let a = std::mem::take(&mut self.acc);
        let game = (a.frames > 0).then(|| {
            let n = a.frames as f64;
            GameTiming {
                game_gpu_ms: (a.game_gpu / n) as f32,
                game_frame_interval_ms: (a.interval / n) as f32,
                game_latency_ms: if a.latency_frames > 0 { (a.latency / a.latency_frames as f64) as f32 } else { 0.0 },
                compositor_gpu_ms: (a.compositor_gpu / n) as f32,
                compositor_cpu_ms: (a.compositor_cpu / n) as f32,
                frames: a.frames,
                reprojected: a.reprojected,
            }
        });
        Some(DriverStats {
            presents_per_s: rate(counters.presents, last.presents),
            new_frames_per_s: rate(counters.new, last.new),
            repeated_frames_per_s: rate(counters.repeated, last.repeated),
            frames_to_encoder_per_s: rate(counters.frames_sent, last.frames_sent),
            starved_per_s: rate(counters.starved, last.starved),
            pacing_compositor,
            throttle,
            motion_smoothing,
            game,
        })
    }

    /// Adds the frames SteamVR timed since the last call.
    fn read_timing(&mut self) {
        let mut buf = [Compositor_FrameTiming::default(); 64];
        // The mode that worked last time, else each in turn (SteamVR has no timing to give
        // before its compositor runs, so a refusal is not final).
        let order: Vec<usize> = match self.mode {
            Some(m) => vec![m],
            None => (0..MODES.len()).collect(),
        };
        for m in order {
            let (size, frames) = MODES[m];
            let out = &mut buf[..frames];
            if host().frame_timings(out, size) {
                if self.mode != Some(m) {
                    log::info!("SteamVR frame timing: {size}-byte records, {frames} per call");
                    self.mode = Some(m);
                }
                let mut costs = (0.0, 0u32);
                for t in out.iter() {
                    if self.add(t) {
                        // The game's longer half: on the GPU (with the compositor, which shares
                        // it) or on the CPU, from its poses to its frame.
                        let gpu = t.m_flPreSubmitGpuMs + t.m_flPostSubmitGpuMs + t.m_flCompositorRenderGpuMs;
                        let cost = gpu.max(t.m_flNewFrameReadyMs - t.m_flNewPosesReadyMs);
                        if cost > 0.0 && cost < 1000.0 {
                            costs = (costs.0 + cost, costs.1 + 1);
                        }
                    }
                }
                if costs.1 > 0 {
                    direct_mode::note_game_cost(costs.0 / costs.1 as f32);
                }
                return;
            }
        }
    }

    /// Counts a frame; `false` if it is empty or was counted before.
    fn add(&mut self, t: &Compositor_FrameTiming) -> bool {
        // Unfilled records, and frames already counted. A restarted compositor counts from 0
        // again: a jump back by more than a few seconds of frames starts over.
        if t.m_nFrameIndex == 0 {
            return false;
        }
        if t.m_nFrameIndex <= self.last_frame && self.last_frame - t.m_nFrameIndex < 2000 {
            return false;
        }
        self.last_frame = t.m_nFrameIndex;
        let a = &mut self.acc;
        a.frames += 1;
        a.game_gpu += (t.m_flPreSubmitGpuMs + t.m_flPostSubmitGpuMs) as f64;
        a.interval += t.m_flClientFrameIntervalMs as f64;
        let latency = t.m_flNewFrameReadyMs - t.m_flWaitGetPosesCalledMs;
        if latency > 0.0 && latency < 1000.0 {
            a.latency += latency as f64;
            a.latency_frames += 1;
        }
        a.compositor_gpu += t.m_flCompositorRenderGpuMs as f64;
        a.compositor_cpu += t.m_flCompositorRenderCpuMs as f64;
        let reprojection = VRCompositor_ReprojectionReason_Cpu
            | VRCompositor_ReprojectionReason_Gpu
            | VRCompositor_ReprojectionAsync
            | VRCompositor_ReprojectionMotion;
        if t.m_nReprojectionFlags & reprojection != 0 {
            a.reprojected += 1;
        }
        true
    }
}
