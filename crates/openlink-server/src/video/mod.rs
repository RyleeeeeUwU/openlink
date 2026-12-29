//! Video pipeline: compositor frames from the driver -> NV12 -> H.265.
//!
//! ```text
//!  driver (vrserver)                       server, video thread
//!  ─────────────────                       ─────────────────────────────────────────────────
//!  GBM dmabufs ──fds once──────────────►  import as VkImages (DRM format modifier)
//!  Present ──Frame{textures, bounds}───►  wait on the dmabufs' implicit write fences
//!                                          compute: both eyes -> side-by-side NV12  ──┐
//!            ◄──Release{frame}──────────  (textures free again)                       │
//!                                          encode queue: Vulkan Video H.265  ◄─────────┘
//!                                          -> Annex B bitstream -> UDP to the headset
//! ```
//!
//! That is Linux. On Windows the textures are D3D11 shared textures: the server opens them
//! with D3D11 and copies each frame into textures Vulkan can import, ordered by fences
//! ([`d3d`]); the rest is the same.
//!
//! Each frame goes to the headset as [`openlink_protocol::video`] datagrams, with the HMD pose
//! SteamVR rendered it with. New headsets and reported losses get an IDR. Over a USB cable, and
//! where the encoder allows it, a frame is sent while it is still being encoded ([`Outgoing`]).
//!
//! With SteamVR's motion smoothing on, frames the game missed are synthesized from its last two
//! on the way ([`motion`]).
//!
//! One frame is in flight at a time. If frames queue up while one is encoded, only the newest
//! is processed and the older ones are released straight away.

mod convert;
#[cfg(windows)]
mod d3d;
mod encode;
mod import;
mod motion;
mod qp_map;
mod vk;

use crate::config::Settings;
use crate::session::{Status, HeadsetLink};
use ash::vk as avk;
use import::{color_range, Imported};
use openlink_protocol::video_ipc::{self as vipc, Attachment, Channel, DriverVideoMsg, Listener, ServerVideoMsg};
use openlink_protocol::{self as proto, video};
use std::collections::HashMap;
use std::io::Write;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, IntoRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vk::{check, Context, Result};

pub struct VideoService {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone)]
struct Shared {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    dump: Option<PathBuf>,
    sink: Option<Arc<HeadsetLink>>,
}

impl VideoService {
    /// Listens for the driver. `dump`: append every encoded frame to this file (raw H.265).
    /// `sink`: where frames go (the headset session).
    pub fn start(
        status: Arc<Mutex<Status>>,
        settings: Arc<Mutex<Settings>>,
        sink: Option<HeadsetLink>,
        dump: Option<PathBuf>,
    ) -> std::io::Result<Self> {
        let listener = Listener::bind()?;
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Shared { status, settings, dump, sink: sink.map(Arc::new) };
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("openlink-video".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept(200) {
                            Ok(Some(ch)) => {
                                log::info!("video: driver connected");
                                Connection::new(&shared).run(&ch, &stop);
                                log::info!("video: driver disconnected");
                            }
                            Ok(None) => {}
                            Err(e) => {
                                log::error!("video: accept: {e}");
                                std::thread::sleep(Duration::from_secs(1));
                            }
                        }
                    }
                })?
        };
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for VideoService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Rate frames are sent at: well above the stream's average (so a frame still leaves in a
/// couple of milliseconds) but below what Wi-Fi absorbs in one burst.
const PACING_BPS: f64 = 1.2e9;
/// The same over a USB cable. Its network stage took 16-18 us per KB on a Quest 3, so it drains
/// at 450-490 Mbit/s: sent faster, most of a frame only waits in a buffer on the way, and
/// frames over 200 KB overflowed one every 10 seconds or so.
const USB_PACING_BPS: f64 = 450e6;
/// Never slower than this many times the stream's bitrate, so a frame is out well before the
/// next one at any setting.
const MIN_PACING_RATIO: f64 = 2.5;

/// Whether the headset at `addr` is on a USB cable: both kinds of link are relayed from loopback.
fn is_usb(addr: std::net::SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// The rate to send a frame at to `addr`.
fn pacing_bps(addr: std::net::SocketAddr, stream_bps: u64) -> f64 {
    if is_usb(addr) {
        (MIN_PACING_RATIO * stream_bps as f64).clamp(USB_PACING_BPS, PACING_BPS)
    } else {
        PACING_BPS
    }
}

/// Spaces datagrams out to a rate.
struct Pace {
    bps: f64,
    since: Instant,
    /// Bytes sent since then.
    sent: usize,
}

impl Pace {
    fn new(bps: f64) -> Self {
        Self { bps, since: Instant::now(), sent: 0 }
    }

    fn due(&self) -> Duration {
        Duration::from_secs_f64(self.sent as f64 * 8.0 / self.bps)
    }

    /// Waits until the next datagram, of `bytes`, may go.
    fn wait(&mut self, bytes: usize) {
        let due = self.due();
        while self.since.elapsed() < due {
            std::hint::spin_loop();
        }
        self.sent += bytes;
    }

    /// There was nothing to send for a while: that time is not made up for by sending faster.
    fn resume(&mut self) {
        if self.since.elapsed() > self.due() {
            *self = Self::new(self.bps);
        }
    }
}

/// A frame for the sender thread. It is either complete, or on its way out of the encoder, which
/// takes about 9 ms on an RX 6800: over a USB cable, sending a Quest 3 frame takes another 4 ms
/// at [`USB_PACING_BPS`] if it only starts then, and next to nothing if it goes out meanwhile.
struct Outgoing {
    info: video::FrameInfo,
    /// The bitstream's length, if it is complete.
    len: Option<usize>,
    pieces: std::sync::mpsc::Receiver<Piece>,
}

enum Piece {
    /// The next part of the bitstream.
    Bytes(Vec<u8>),
    /// That was all; complete since then (`time::monotonic_ns`). The channel closing without
    /// this means that the encode failed.
    End(i64),
}

impl Outgoing {
    fn complete(info: video::FrameInfo, bitstream: Vec<u8>) -> Self {
        let (tx, pieces) = std::sync::mpsc::channel();
        let len = Some(bitstream.len());
        let _ = tx.send(Piece::Bytes(bitstream));
        let _ = tx.send(Piece::End(proto::time::monotonic_ns()));
        Self { info, len, pieces }
    }
}

/// Sends frames to the headset from its own thread, paced: Wi-Fi access points drop from a
/// few hundred back-to-back datagrams once their queue fills. Ends when the sender is dropped.
fn spawn_sender(sink: Option<Arc<HeadsetLink>>) -> std::sync::mpsc::SyncSender<Outgoing> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Outgoing>(1);
    std::thread::Builder::new()
        .name("video-send".into())
        .spawn(move || {
            let mut packetizer = video::Packetizer::default();
            for Outgoing { info, len, pieces } in rx {
                let Some((sink, addr)) = sink.as_deref().and_then(|s| Some((s, s.headset()?))) else { continue };
                if len.is_some() {
                    sink.note_sent(info.present_ns, proto::time::monotonic_ns());
                }
                let fec = if info.idr { sink.idr_fec_percent() } else { sink.fec_percent() };
                let mut pace = Pace::new(pacing_bps(addr, sink.video_bitrate_bps()));
                let number = packetizer.begin(&info, fec, len);
                loop {
                    let piece = pieces.try_recv().or_else(|_| {
                        let piece = pieces.recv();
                        pace.resume();
                        piece
                    });
                    let send = |d: &[u8]| {
                        pace.wait(d.len());
                        let _ = sink.send(d, addr);
                    };
                    match piece {
                        Ok(Piece::Bytes(bytes)) => packetizer.write(&bytes, send),
                        Ok(Piece::End(at_ns)) => {
                            // What the network adds to a frame sent while it was encoded is
                            // whatever is left to do from here on.
                            if len.is_none() {
                                sink.note_sent(info.present_ns, at_ns);
                            }
                            packetizer.finish(send);
                            if info.idr {
                                sink.note_idr_sent(number);
                            }
                            break;
                        }
                        // The rest never comes; the headset sees that with the next frame.
                        Err(_) => break,
                    }
                }
            }
        })
        .expect("spawn video sender");
    tx
}

struct Frame {
    id: u64,
    eyes: [vipc::EyeLayer; 2],
    overlay: Option<[vipc::EyeLayer; 2]>,
    hmd_pose: [[f32; 4]; 3],
    present_ns: i64,
    /// Motion smoothing is on: which of the game's frames this is.
    smooth_content: Option<u64>,
}

/// What to encode: per-eye picture size (after foveation) and frame rate.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    eye_width: u32,
    eye_height: u32,
    /// How the eyes are squeezed into `eye_width` x `eye_height`. A change rebuilds the
    /// pipeline, whose first frame is an IDR, as the headset's decoder needs for the new size.
    foveation: Option<proto::foveation::Foveation>,
    /// The headset's FOV, for the foveated quality falloff.
    fov: Option<[proto::Fov; 2]>,
    fps: f32,
    /// The bitrate to start at. Not part of the comparison: adaptive bitrate changes it live
    /// ([`encode::Encoder::set_bitrate`]), without a new pipeline.
    bitrate_bps: u64,
    /// The bitrate setting, which adaptive bitrate never exceeds. Not part of the comparison
    /// either: see [`encode::Encoder::suits`].
    highest_bps: u64,
}

impl Target {
    /// Whether `other` can be encoded by the pipeline made for `self`.
    fn same_stream(&self, other: &Self) -> bool {
        Self { bitrate_bps: other.bitrate_bps, highest_bps: other.highest_bps, ..*self } == *other
    }
}

impl Target {
    fn current(shared: &Shared) -> Self {
        let settings = shared.settings.lock().unwrap().clone();
        let status = shared.status.lock().unwrap();
        // The size the headset was told, squeezed by foveation (SteamVR renders larger,
        // corrected for the lens, and the converter downsamples).
        // Before a headset connects, the setting applied to a Quest 3 so the pipeline
        // can be tested.
        let (eye_width, eye_height, foveation, fov, fps) = match &status.headset {
            Some(h) => {
                let (w, h2) = h.stream.coded_eye_size();
                (w, h2, h.stream.foveation, Some(h.info.fov), h.stream.refresh_rate)
            }
            None => {
                // A Quest 3's stream (`HeadsetInfo::render_size`, the FOV its runtime reports),
                // foveated like a real one: unfoveated, its 3172x3428 eyes took 24 ms to encode,
                // running flat out while SteamVR was open without a headset.
                let left = proto::Fov { angle_left: -0.942, angle_right: 0.698, angle_up: 0.768, angle_down: -0.960 };
                let fov = [left, proto::Fov { angle_left: -left.angle_right, angle_right: -left.angle_left, ..left }];
                let (center, band) = (settings.center_resolution_percent, settings.foveation_band_percent);
                let size = proto::StreamSize::new((3172, 3428), &fov, center, band);
                let (w, h) = size.coded_eye_size();
                (w, h, size.foveation, Some(fov), settings.refresh_rate)
            }
        };
        Self {
            eye_width,
            eye_height,
            foveation,
            fov,
            fps,
            bitrate_bps: shared
                .sink
                .as_deref()
                .filter(|s| s.headset().is_some())
                .map_or(settings.bitrate_mbps as u64 * 1_000_000, HeadsetLink::video_bitrate_bps),
            highest_bps: settings.bitrate_mbps as u64 * 1_000_000,
        }
    }

    /// Shrinks the eyes (keeping their aspect) until two side by side fit the encoder. Only for
    /// an encoder that takes less than the headset's decoder does: the size already fits that
    /// one ([`proto::StreamSize`]). The headset is not told and still sets up for the larger one.
    fn fit(mut self, max: avk::Extent2D) -> Self {
        let scale = (max.width as f32 / (2 * self.eye_width) as f32)
            .min(max.height as f32 / self.eye_height as f32)
            .min(1.0);
        if scale < 1.0 {
            let even = |v: f32| ((v.floor() as u32) & !1).max(2);
            let (w, h) = (even(self.eye_width as f32 * scale), even(self.eye_height as f32 * scale));
            log::warn!(
                "video: {}x{} per eye does not fit the encoder's {}x{}; encoding {w}x{h} per eye",
                self.eye_width,
                self.eye_height,
                max.width,
                max.height
            );
            self.eye_width = w;
            self.eye_height = h;
        }
        self
    }
}

/// QP added at the edge of the view when foveated (0 in the full-quality circle). Every 6 QP
/// halves the bits a block gets, so this is about 40% of the center's bits per pixel, on top
/// of the edge's already squeezed resolution.
const EDGE_QP_OFFSET: f32 = 8.0;

/// Windows: how long to wait on the CPU for SteamVR to finish a frame before converting it
/// anyway (the GPU then waits for it, as it always does).
#[cfg(windows)]
const SOURCE_WAIT_MS: u32 = 100;

/// How long to wait before building a pipeline again after it failed.
const PIPELINE_RETRY: Duration = Duration::from_secs(1);

/// GPU objects for one encode configuration.
struct Pipeline {
    /// What was asked for, before fitting it to the encoder.
    requested: Target,
    converter: convert::Converter,
    /// Motion smoothing (created when SteamVR first asks for it).
    motion: Option<motion::Motion>,
    motion_failed: bool,
    encoder: encode::Encoder,
    pool: avk::CommandPool,
    cmd: avk::CommandBuffer,
    fence: avk::Fence,
    converted: avk::Semaphore,
    /// Receive the compositor's write fences, one per texture read (two eyes, two overlay).
    /// Linux only; Windows waits on [`vk::Context::copied`].
    #[cfg_attr(windows, allow(dead_code))]
    fence_sems: [avk::Semaphore; 4],
    /// Compositor write fences seen: already signalled, still pending, unavailable.
    fence_stats: (u32, u32, u32),
    /// With [`encode::Encoder::pipelined`]: `converted` and this alternate, as an encode may still
    /// wait on the previous convert's.
    converted_spare: avk::Semaphore,
    /// With [`encode::Encoder::pipelined`]: finishes encodes and sends them (created on first use).
    finisher: Option<Finisher>,
}

/// When and with what pose a frame was rendered, and when its convert ran.
struct FrameMeta {
    present_ns: i64,
    hmd_pose: [[f32; 4]; 3],
    /// Made by motion smoothing.
    synthesized: bool,
    t0: Instant,
    /// SteamVR's frame finished (Windows; `t0` elsewhere): `t0` to here is waiting for it.
    ready: Instant,
    t1: Instant,
}

struct FinishJob {
    pending: encode::Pending,
    /// `None` when no headset is connected (nothing to send).
    info: Option<video::FrameInfo>,
    /// Send it while it is being encoded.
    early: bool,
    /// Return the bitstream (for `--dump-video`).
    keep: bool,
}

struct FinishDone {
    /// Bytes, and the bitstream if it was to be kept.
    result: std::result::Result<(usize, Option<Vec<u8>>), encode::FinishError>,
    idr: bool,
    encode: Duration,
    send_error: bool,
}

/// [`encode::Encoder::pipelined`]: a thread that waits for each encode and sends it to the headset the
/// moment it is done (or before: [`Outgoing`]), while the video thread converts the next frame.
struct Finisher {
    jobs: Option<std::sync::mpsc::SyncSender<FinishJob>>,
    done: std::sync::mpsc::Receiver<FinishDone>,
    /// The frame being encoded.
    in_flight: Option<FrameMeta>,
    thread: Option<JoinHandle<()>>,
}

impl Finisher {
    fn new(sender: std::sync::mpsc::SyncSender<Outgoing>) -> Self {
        let (jobs, rx) = std::sync::mpsc::sync_channel::<FinishJob>(1);
        let (done_tx, done) = std::sync::mpsc::sync_channel::<FinishDone>(1);
        let thread = std::thread::Builder::new()
            .name("video-finish".into())
            .spawn(move || {
                // How long the last encode took.
                let mut encode = Duration::ZERO;
                for FinishJob { pending, info, early, keep } in rx {
                    let (idr, submitted) = (pending.idr, pending.submitted);
                    let info = info.map(|i| video::FrameInfo { idr, ..i });
                    // A failure: the sender is still busy with the previous frame.
                    let mut send_error = false;
                    let result = match info {
                        Some(info) if early => {
                            let (tx, pieces) = std::sync::mpsc::channel();
                            send_error = sender.try_send(Outgoing { info, len: None, pieces }).is_err();
                            pending.finish_in_parts(encode, |part| {
                                let _ = tx.send(match part {
                                    Some(bytes) => Piece::Bytes(bytes.to_vec()),
                                    None => Piece::End(proto::time::monotonic_ns()),
                                });
                            })
                        }
                        _ => pending.finish(),
                    };
                    encode = submitted.elapsed();
                    let result = result.map(|bitstream| {
                        let bytes = bitstream.len();
                        let kept = keep.then(|| bitstream.clone());
                        if let Some(info) = info.filter(|_| !early) {
                            send_error = sender.try_send(Outgoing::complete(info, bitstream)).is_err();
                        }
                        (bytes, kept)
                    });
                    if done_tx.send(FinishDone { result, idr, encode, send_error }).is_err() {
                        return;
                    }
                }
            })
            .expect("spawn video finisher");
        Self { jobs: Some(jobs), done, in_flight: None, thread: Some(thread) }
    }

    fn start(&mut self, job: FinishJob, meta: FrameMeta) {
        if let Some(jobs) = &self.jobs {
            if jobs.send(job).is_ok() {
                self.in_flight = Some(meta);
            }
        }
    }

    /// Waits for the frame in flight, if there is one.
    fn wait(&mut self) -> Option<(FrameMeta, FinishDone)> {
        let meta = self.in_flight.take()?;
        self.done.recv().ok().map(|d| (meta, d))
    }

    /// Finishes what is in flight and ends the thread.
    fn join(mut self) {
        let _ = self.wait();
        self.jobs.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Pipeline {
    fn new(ctx: &Context, requested: Target) -> Result<Self> {
        let target = requested.fit(encode::max_extent(ctx)?);
        // Foveated: besides the squeezed resolution, fewer bits toward the edge of the view,
        // in a circle around each lens's axis. Rate control holds the bitrate, so what the
        // edges give up goes to the center. The padding past the eyes is black either way.
        let (ew, eh) = (target.eye_width, target.eye_height);
        let qp_offset = |x: u32, y: u32| -> f32 {
            let (Some(f), Some(fov)) = (target.foveation, target.fov) else { return 0.0 };
            if x >= 2 * ew || y >= eh {
                return EDGE_QP_OFFSET;
            }
            let eye = (x / ew) as usize;
            let p = [(x - eye as u32 * ew) as f32 / ew as f32, y as f32 / eh as f32];
            EDGE_QP_OFFSET * f.falloff(&fov, eye, p)
        };
        let encoder = encode::Encoder::new(
            ctx,
            &encode::EncoderConfig {
                width: 2 * target.eye_width,
                height: target.eye_height,
                fps: target.fps,
                bitrate_bps: target.bitrate_bps,
                highest_bps: target.highest_bps,
                qp_offset: (target.foveation.is_some() && target.fov.is_some()).then_some(&qp_offset as _),
            },
        )?;
        let converter = match convert::Converter::new(
            ctx,
            encoder.layout.coded_width,
            encoder.layout.coded_height,
            target.eye_width,
            target.eye_height,
            target.foveation,
        ) {
            Ok(c) => c,
            Err(e) => {
                encoder.destroy(ctx);
                return Err(e);
            }
        };
        // The rest, destroyed again (with the converter and encoder) if any of it fails.
        let rest = (|| -> Result<_> {
            let mut undo = vk::Undo::new(ctx);
            let pool = ctx.command_pool(ctx.compute_family)?;
            // SAFETY (every `undo` step): objects just created, never submitted.
            undo.push(move |c| unsafe { c.device.destroy_command_pool(pool, None) });
            let cmd = ctx.command_buffer(pool)?;
            let fence = ctx.fence()?;
            undo.push(move |c| unsafe { c.device.destroy_fence(fence, None) });
            let mut semaphore = || -> Result<avk::Semaphore> {
                let s = ctx.semaphore()?;
                undo.push(move |c| unsafe { c.device.destroy_semaphore(s, None) });
                Ok(s)
            };
            let sems = [semaphore()?, semaphore()?, semaphore()?, semaphore()?, semaphore()?, semaphore()?];
            undo.disarm();
            Ok((pool, cmd, fence, sems))
        })();
        let (pool, cmd, fence, [converted, converted_spare, s0, s1, s2, s3]) = match rest {
            Ok(r) => r,
            Err(e) => {
                converter.destroy(ctx);
                encoder.destroy(ctx);
                return Err(e);
            }
        };
        Ok(Self {
            requested,
            converter,
            motion: None,
            motion_failed: false,
            encoder,
            cmd,
            pool,
            fence,
            converted,
            fence_sems: [s0, s1, s2, s3],
            fence_stats: (0, 0, 0),
            converted_spare,
            finisher: None,
        })
    }

    fn destroy(mut self, ctx: &Context) {
        // The finisher may still read the encoder's bitstream buffer.
        if let Some(f) = self.finisher.take() {
            f.join();
        }
        // SAFETY: the device is idle (caller).
        unsafe {
            let d = &ctx.device;
            d.destroy_fence(self.fence, None);
            d.destroy_semaphore(self.converted, None);
            d.destroy_semaphore(self.converted_spare, None);
            self.fence_sems.iter().for_each(|&s| d.destroy_semaphore(s, None));
            d.destroy_command_pool(self.pool, None);
        }
        if let Some(m) = self.motion {
            m.destroy(ctx);
        }
        self.converter.destroy(ctx);
        self.encoder.destroy(ctx);
    }

    /// Motion smoothing for this stream, created on first use. `None` while its shaders compile
    /// or if it cannot be had: the game's frames then repeat, as without the setting.
    fn motion_for(&mut self, ctx: &Context) -> Option<&mut motion::Motion> {
        if self.motion_failed {
            return None;
        }
        if self.motion.is_none() {
            let (w, h) = self.requested.foveation.map_or((self.requested.eye_width, self.requested.eye_height), |f| (f.full[0], f.full[1]));
            match motion::Motion::new(ctx, w, h) {
                Ok(m) => {
                    self.converter.bind_shift(ctx, m.shift_view());
                    self.motion = Some(m);
                }
                Err(e) => {
                    log::error!("video: no motion smoothing: {e}");
                    self.motion_failed = true;
                }
            }
        }
        match self.motion.as_mut()?.ready(false) {
            Ok(true) => self.motion.as_mut(),
            Ok(false) => None,
            Err(e) => {
                log::error!("video: no motion smoothing: {e}");
                self.motion_failed = true;
                None
            }
        }
    }

    /// Converts the frame on the compute queue and waits for it, so the textures can be
    /// released before encoding.
    /// `overlay`: SteamVR's own layer to draw over an application's, with its bounds.
    ///
    /// Returns when SteamVR's frame was ready and, if the picture was synthesized (motion
    /// smoothing), its pose.
    fn convert(
        &mut self,
        ctx: &Context,
        frame: &Frame,
        eyes: [&Imported; 2],
        overlay: Option<([&Imported; 2], [[f32; 4]; 2])>,
    ) -> Result<(Instant, Option<[[f32; 4]; 3]>)> {
        let frame_id = frame.id;
        let bounds = frame.eyes.map(|e| e.bounds);
        let smooth = frame.smooth_content.filter(|_| self.motion_for(ctx).is_some());
        let mut synthesized = None;
        let d = &ctx.device;
        // When SteamVR's frame was finished: Windows waits for it here, on the CPU, so the
        // statistics can tell a late frame (the game still rendering) from a slow convert.
        // Linux: not known; the convert's time includes it.
        #[cfg(not(windows))]
        let ready = Instant::now();
        // Every distinct texture this frame reads.
        let mut unique: Vec<&Imported> = Vec::new();
        for img in eyes.iter().chain(overlay.iter().flat_map(|(o, _)| o.iter())) {
            if !unique.iter().any(|u| u.handle == img.handle) {
                unique.push(img);
            }
        }
        let mut waits = Vec::new();
        // Timeline semaphore values for `waits` (Windows), or empty (binary semaphores).
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut wait_values = Vec::new();
        #[cfg(target_os = "linux")]
        self.wait_for_compositor(ctx, &unique, &mut waits);
        #[cfg(windows)]
        let ready = {
            // Copy the driver's textures into the ones Vulkan imported, once the compositor's
            // rendering is done (the driver's frame fence); then wait for the copies.
            if !ctx.d3d.wait_driver_cpu(frame_id, SOURCE_WAIT_MS)? && ctx.d3d.has_driver_fence() {
                log::debug!("video: frame {frame_id} not finished by SteamVR within {SOURCE_WAIT_MS} ms");
            }
            let ready = Instant::now();
            let pairs: Vec<_> = unique.iter().map(|i| (&i.d3d.copy, &i.d3d.src)).collect();
            let fenced = ctx.d3d.has_driver_fence() as u32 * unique.len() as u32;
            self.fence_stats.1 += fenced;
            self.fence_stats.2 += unique.len() as u32 - fenced;
            let value = ctx.d3d.copy(frame_id, &pairs)?;
            match ctx.copied {
                Some(sem) => {
                    waits.push(sem);
                    wait_values.push(value);
                }
                None => ctx.d3d.wait_cpu(value)?,
            }
            ready
        };
        #[cfg(not(windows))]
        let _ = frame_id;

        // Dmabufs come from the "foreign" queue family; D3D11 memory and NVIDIA's opaque fds
        // (shared by the same driver) from "external".
        #[cfg(target_os = "linux")]
        let owner = |img: &Imported| if img.dmabuf { avk::QUEUE_FAMILY_FOREIGN_EXT } else { avk::QUEUE_FAMILY_EXTERNAL };
        #[cfg(windows)]
        let owner = |_: &Imported| avk::QUEUE_FAMILY_EXTERNAL;
        let ownership = |img: &Imported, acquire: bool| {
            let (src_q, dst_q) = if acquire {
                (owner(img), ctx.compute_family)
            } else {
                (ctx.compute_family, owner(img))
            };
            let b = avk::ImageMemoryBarrier2::default()
                .image(img.image)
                .subresource_range(color_range())
                .src_queue_family_index(src_q)
                .dst_queue_family_index(dst_q);
            if acquire {
                b.old_layout(avk::ImageLayout::GENERAL)
                    .new_layout(avk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .dst_stage_mask(avk::PipelineStageFlags2::COMPUTE_SHADER)
                    .dst_access_mask(avk::AccessFlags2::SHADER_SAMPLED_READ)
            } else {
                b.old_layout(avk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .new_layout(avk::ImageLayout::GENERAL)
                    .src_stage_mask(avk::PipelineStageFlags2::COMPUTE_SHADER)
                    .src_access_mask(avk::AccessFlags2::SHADER_SAMPLED_READ)
            }
        };
        let mut acquire: Vec<_> = unique.iter().map(|i| ownership(i, true)).collect();
        acquire.push(
            avk::ImageMemoryBarrier2::default()
                .image(self.encoder.src)
                .subresource_range(color_range())
                .old_layout(avk::ImageLayout::UNDEFINED)
                .new_layout(avk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .dst_stage_mask(avk::PipelineStageFlags2::COPY)
                .dst_access_mask(avk::AccessFlags2::TRANSFER_WRITE),
        );
        let release: Vec<_> = unique.iter().map(|i| ownership(i, false)).collect();

        self.converter.bind_eyes(ctx, eyes[0].view, eyes[1].view, overlay.map(|(o, _)| (o[0].view, o[1].view)));
        // SAFETY: our command buffer is idle (we wait for its fence every frame).
        unsafe {
            check(
                d.begin_command_buffer(self.cmd, &avk::CommandBufferBeginInfo::default().flags(avk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)),
                "vkBeginCommandBuffer",
            )?;
            d.cmd_pipeline_barrier2(self.cmd, &avk::DependencyInfo::default().image_memory_barriers(&acquire));
            if let (Some(content), Some(m)) = (smooth, &mut self.motion) {
                if !m.holds(content) {
                    m.record_frame(ctx, self.cmd, eyes.map(|e| e.view), bounds, content, frame.present_ns, frame.hmd_pose);
                } else if let Some(fov) = &self.requested.fov {
                    synthesized = m.record_shift(ctx, self.cmd, fov, frame.present_ns);
                }
            }
            self.converter.record(ctx, self.cmd, bounds, overlay.map(|(_, b)| b), synthesized.is_some(), self.encoder.src);
            d.cmd_pipeline_barrier2(self.cmd, &avk::DependencyInfo::default().image_memory_barriers(&release));
            check(d.end_command_buffer(self.cmd), "vkEndCommandBuffer")?;
            let stages = vec![avk::PipelineStageFlags::COMPUTE_SHADER; waits.len()];
            let cmds = [self.cmd];
            let signal = [self.converted];
            let mut timeline = avk::TimelineSemaphoreSubmitInfo::default().wait_semaphore_values(&wait_values);
            let submit = avk::SubmitInfo::default()
                .wait_semaphores(&waits)
                .wait_dst_stage_mask(&stages)
                .command_buffers(&cmds)
                .signal_semaphores(&signal);
            let submit = if wait_values.is_empty() { submit } else { submit.push_next(&mut timeline) };
            check(d.queue_submit(ctx.compute_queue, &[submit], self.fence), "vkQueueSubmit (convert)")?;
            ctx.wait_fence(self.fence, "convert")?;
        }
        Ok((ready, synthesized))
    }

    /// Linux: makes `waits` wait for the compositor's rendering into the textures (implicit
    /// dmabuf fences).
    #[cfg(target_os = "linux")]
    fn wait_for_compositor(&mut self, ctx: &Context, unique: &[&Imported], waits: &mut Vec<avk::Semaphore>) {
        for (eye, sem) in unique.iter().zip(self.fence_sems) {
            let Some(sync) = eye.write_fence() else {
                self.fence_stats.2 += 1;
                continue;
            };
            // Diagnostics: is the compositor's write still in flight when we get here?
            let mut pfd = libc::pollfd { fd: sync.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: valid fd and pollfd.
            let signaled = unsafe { libc::poll(&mut pfd, 1, 0) } == 1;
            if signaled { self.fence_stats.0 += 1 } else { self.fence_stats.1 += 1 }
            let info = avk::ImportSemaphoreFdInfoKHR::default()
                .semaphore(sem)
                .flags(avk::SemaphoreImportFlags::TEMPORARY)
                .handle_type(avk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                .fd(sync.as_raw_fd());
            // SAFETY: valid semaphore and sync file; Vulkan owns the fd on success.
            match unsafe { ctx.ext_sem_fd.import_semaphore_fd(&info) } {
                Ok(()) => {
                    let _ = sync.into_raw_fd();
                    waits.push(sem);
                }
                Err(e) => log::warn!("video: cannot import compositor fence: {e:?}"),
            }
        }
    }
}

#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    frames: u32,
    skipped: u32,
    /// Frames made by motion smoothing.
    synthesized: u32,
    bytes: u64,
    max_bytes: usize,
    idrs: u32,
    /// Waiting for SteamVR to finish the frame.
    wait: Duration,
    max_wait: Duration,
    convert: Duration,
    max_convert: Duration,
    encode: Duration,
    max_encode: Duration,
    send_errors: u32,
}

impl Stats {
    fn add(&mut self, meta: &FrameMeta, bytes: usize, idr: bool, encode: Duration, send_error: bool) {
        self.since.get_or_insert(meta.t0);
        let wait = meta.ready.saturating_duration_since(meta.t0);
        let convert = meta.t1.saturating_duration_since(meta.ready);
        self.wait += wait;
        self.max_wait = self.max_wait.max(wait);
        self.frames += 1;
        self.bytes += bytes as u64;
        self.max_bytes = self.max_bytes.max(bytes);
        self.idrs += idr as u32;
        self.synthesized += meta.synthesized as u32;
        self.convert += convert;
        self.max_convert = self.max_convert.max(convert);
        self.encode += encode;
        self.max_encode = self.max_encode.max(encode);
        self.send_errors += send_error as u32;
    }

    fn elapsed(&self) -> Duration {
        self.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// The figures the statistics window shows.
    fn summary(&self, target_mbps: f32, max_mbps: u32, fec_percent: u8) -> crate::stats::EncoderStats {
        let secs = self.elapsed().as_secs_f64().max(1e-3);
        let n = self.frames.max(1) as f64;
        let ms = |d: Duration| (d.as_secs_f64() * 1e3) as f32;
        crate::stats::EncoderStats {
            at: Instant::now(),
            fps: (self.frames as f64 / secs) as f32,
            mbps: (self.bytes as f64 * 8.0 / secs / 1e6) as f32,
            target_mbps,
            max_mbps: max_mbps as f32,
            fec_percent,
            kb_per_frame: (self.bytes as f64 / n / 1e3) as f32,
            max_kb: self.max_bytes as f32 / 1e3,
            idrs: self.idrs,
            wait_ms: (ms(self.wait) as f64 / n) as f32,
            wait_max_ms: ms(self.max_wait),
            convert_ms: (ms(self.convert) as f64 / n) as f32,
            convert_max_ms: ms(self.max_convert),
            encode_ms: (ms(self.encode) as f64 / n) as f32,
            encode_max_ms: ms(self.max_encode),
            skipped: self.skipped,
            synthesized_fps: (self.synthesized as f64 / secs) as f32,
            send_errors: self.send_errors,
        }
    }
}

struct Connection<'a> {
    shared: &'a Shared,
    ctx: Option<Context>,
    imports: HashMap<u64, Imported>,
    pipeline: Option<Pipeline>,
    dump: Option<std::fs::File>,
    /// `<dump>.poses`: one line per dumped frame.
    dump_poses: Option<std::fs::File>,
    stats_frames_total: u64,
    /// Frames for the sender thread, which paces them onto the network.
    sender: std::sync::mpsc::SyncSender<Outgoing>,
    /// A frame sent while it was being encoded turned out different at the end: they are only
    /// sent complete from then on.
    torn: bool,
    /// Logged every 5 s.
    stats: Stats,
    /// For the statistics window, every second.
    window_stats: Stats,
    /// The bitrate the encoder was last given.
    bitrate_bps: u64,
    failed: bool,
    /// When to try building the pipeline again after it failed.
    pipeline_retry: Option<Instant>,
    eye_layout: Option<String>,
    /// vrserver's process id, from the driver's hello.
    #[cfg_attr(not(windows), allow(dead_code))]
    driver_pid: u32,
    /// Windows: the driver's frame fence, opened once there is a D3D11 device.
    #[cfg_attr(not(windows), allow(dead_code))]
    sync_fence: Option<u64>,
}

impl<'a> Connection<'a> {
    fn new(shared: &'a Shared) -> Self {
        let dump = shared.dump.as_ref().and_then(|p| match std::fs::File::create(p) {
            Ok(f) => {
                log::info!("video: writing H.265 to {}", p.display());
                Some(f)
            }
            Err(e) => {
                log::error!("video: cannot create {}: {e}", p.display());
                None
            }
        });
        let dump_poses = shared
            .dump
            .as_ref()
            .filter(|_| dump.is_some())
            .and_then(|p| std::fs::File::create(p.with_extension("poses")).ok());
        Self {
            shared,
            dump_poses,
            stats_frames_total: 0,
            ctx: None,
            imports: HashMap::new(),
            pipeline: None,
            dump,
            sender: spawn_sender(shared.sink.clone()),
            torn: false,
            stats: Stats::default(),
            window_stats: Stats::default(),
            bitrate_bps: 0,
            failed: false,
            pipeline_retry: None,
            eye_layout: None,
            driver_pid: 0,
            sync_fence: None,
        }
    }

    fn run(mut self, ch: &Channel, stop: &AtomicBool) {
        let mut buf = vec![0u8; vipc::MAX_MESSAGE];
        let release = |id| {
            let _ = ch.send(&proto::encode(&ServerVideoMsg::Release { frame_id: id }), &[]);
        };
        while !stop.load(Ordering::Acquire) {
            // Wait for something, then drain what is queued so only the newest frame is encoded.
            let mut newest: Option<Frame> = None;
            let mut timeout = 100;
            loop {
                let (n, fds) = match ch.recv(&mut buf, timeout) {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(e) => {
                        if e.kind() != std::io::ErrorKind::UnexpectedEof {
                            log::warn!("video: {e}");
                        }
                        if let Some(f) = newest {
                            release(f.id);
                        }
                        self.shutdown();
                        return;
                    }
                };
                timeout = 0;
                match proto::decode::<DriverVideoMsg>(&buf[..n]) {
                    Ok(DriverVideoMsg::Hello { driver_version, pid }) => {
                        log::info!("video: driver {driver_version} (vrserver pid {pid})");
                        self.driver_pid = pid;
                    }
                    Ok(DriverVideoMsg::TextureSet(set)) => self.import_set(&set, fds),
                    Ok(DriverVideoMsg::TexturesDestroyed { handles }) => self.forget(&handles),
                    Ok(DriverVideoMsg::SyncFence { handle }) => {
                        self.sync_fence = Some(handle);
                        self.open_sync_fence();
                    }
                    Ok(DriverVideoMsg::Frame { frame_id, eyes, overlay, hmd_pose, present_ns, smooth_content }) => {
                        if let Some(old) = newest.replace(Frame { id: frame_id, eyes, overlay, hmd_pose, present_ns, smooth_content }) {
                            self.stats.skipped += 1;
                            self.window_stats.skipped += 1;
                            release(old.id);
                        }
                    }
                    Err(e) => log::warn!("video: bad message from driver: {e}"),
                }
            }
            if let Some(frame) = newest {
                self.process(&frame, &release);
            }
        }
        self.shutdown();
    }

    /// Windows: opens the driver's frame fence on the D3D11 device, once both exist.
    fn open_sync_fence(&mut self) {
        #[cfg(windows)]
        if let Some(ctx) = &self.ctx {
            let Some(handle) = self.sync_fence.take() else { return };
            match ctx.d3d.set_driver_fence(self.driver_pid, handle) {
                Ok(()) => log::info!("video: frame fence shared with the driver"),
                Err(e) => log::error!("video: {e}; frames may be read before the compositor finishes them"),
            }
        }
    }

    fn import_set(&mut self, set: &vipc::TextureSet, fds: Vec<Attachment>) {
        // Linux: one fd per plane rides along. Windows: textures have no planes and nothing
        // rides along.
        let planes: usize = set.textures.iter().map(|t| t.planes.len()).sum();
        if fds.len() != planes {
            log::error!("video: texture set with {planes} planes came with {} fds", fds.len());
            return;
        }
        if self.ctx.is_none() && !self.failed {
            match Context::new(set.render_node) {
                Ok(c) => self.ctx = Some(c),
                Err(e) => {
                    log::error!("video: no Vulkan encoder: {e}");
                    self.failed = true;
                }
            }
            self.open_sync_fence();
        }
        let Some(ctx) = &self.ctx else { return };
        let mut fds = fds.into_iter();
        let mut imported = 0;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut kind = "";
        for tex in &set.textures {
            let tex_fds: Vec<Attachment> = fds.by_ref().take(tex.planes.len()).collect();
            match Imported::new(ctx, set, tex, tex_fds) {
                Ok(img) => {
                    #[cfg(target_os = "linux")]
                    {
                        kind = if img.dmabuf { ", dmabuf" } else { ", opaque fd" };
                    }
                    self.imports.insert(tex.handle, img);
                    imported += 1;
                }
                Err(e) => log::error!("video: cannot import texture {:#x}: {e}", tex.handle),
            }
        }
        log::info!(
            "video: imported {imported} of {} {}x{} {} textures (modifier {:#x}, {} plane(s){kind})",
            set.textures.len(),
            set.width,
            set.height,
            String::from_utf8_lossy(&set.drm_format.to_le_bytes()),
            set.modifier,
            set.textures.first().map_or(0, |t| t.planes.len())
        );
    }

    fn forget(&mut self, handles: &[u64]) {
        let Some(ctx) = &self.ctx else { return };
        ctx.wait_idle();
        for h in handles {
            if let Some(img) = self.imports.remove(h) {
                img.destroy(ctx);
            }
        }
    }

    fn process(&mut self, frame: &Frame, release: &dyn Fn(u64)) {
        let result = self.try_process(frame, release);
        if let Err(e) = result {
            // Errors can come before the frame was released (building the pipeline): SteamVR
            // would find every texture held from then on. Releasing twice is harmless.
            release(frame.id);
            log::error!("video: frame {}: {e}", frame.id);
            if let Some(p) = &self.pipeline {
                p.encoder.failed();
            }
            if self.ctx.as_ref().is_some_and(Context::is_lost) {
                log::error!("video: GPU hung or lost; encoding disabled until the driver reconnects");
                self.abandon();
                return;
            }
            // Rebuild on the next frame.
            if let (Some(ctx), Some(p)) = (&self.ctx, self.pipeline.take()) {
                ctx.wait_idle();
                p.destroy(ctx);
            }
        }
    }

    fn try_process(&mut self, frame: &Frame, release: &dyn Fn(u64)) -> Result<()> {
        let Some(ctx) = &self.ctx else {
            release(frame.id);
            return Ok(());
        };
        let (Some(left), Some(right)) = (self.imports.get(&frame.eyes[0].texture), self.imports.get(&frame.eyes[1].texture)) else {
            release(frame.id);
            return Ok(());
        };
        // What SteamVR submits per eye, logged when it changes (texture sharing, sizes, bounds).
        let layout = format!(
            "left {}x{} bounds {:?}, right {}x{} bounds {:?}, {}",
            left.width,
            left.height,
            frame.eyes[0].bounds,
            right.width,
            right.height,
            frame.eyes[1].bounds,
            if left.handle == right.handle { "one shared texture" } else { "separate textures" }
        );
        if self.eye_layout.as_deref() != Some(&layout) {
            log::info!("video: eyes: {layout}");
            self.eye_layout = Some(layout);
        }
        let target = Target::current(self.shared);
        if self.pipeline.as_ref().is_some_and(|p| !p.requested.same_stream(&target) || !p.encoder.suits(target.highest_bps)) {
            ctx.wait_idle();
            self.pipeline.take().unwrap().destroy(ctx);
        }
        if self.pipeline.is_none() {
            // A pipeline that could not be built is tried again once a second, not every frame:
            // each attempt takes tens of milliseconds, which held SteamVR's textures throughout.
            if self.pipeline_retry.is_some_and(|t| Instant::now() < t) {
                release(frame.id);
                return Ok(());
            }
            let p = Pipeline::new(ctx, target).inspect_err(|_| {
                self.pipeline_retry = Some(Instant::now() + PIPELINE_RETRY);
            })?;
            self.pipeline_retry = None;
            let stats = self.shared.status.lock().unwrap().stats.clone();
            stats.lock().unwrap().gpu = Some(crate::stats::GpuInfo {
                name: ctx.name.clone(),
                width: p.encoder.layout.coded_width,
                height: p.encoder.layout.coded_height,
                quantization_map: ctx.quantization_map,
            });
            self.pipeline = Some(p);
        }
        let p = self.pipeline.as_mut().unwrap();
        p.encoder.set_bitrate(target.bitrate_bps);
        self.bitrate_bps = target.bitrate_bps;

        let t0 = Instant::now();
        // The overlay is drawn only if both its textures are known.
        let overlay = frame.overlay.and_then(|o| {
            let (l, r) = (self.imports.get(&o[0].texture)?, self.imports.get(&o[1].texture)?);
            Some(([l, r], [o[0].bounds, o[1].bounds]))
        });
        let converted = p.convert(ctx, frame, [left, right], overlay);
        release(frame.id);
        let (ready, synthesized) = converted?;
        let hmd_pose = synthesized.unwrap_or(frame.hmd_pose);
        let t1 = Instant::now();
        let sink = self.shared.sink.as_deref();
        if sink.is_some_and(HeadsetLink::take_idr_request) {
            p.encoder.request_idr();
        }
        let meta = FrameMeta { present_ns: frame.present_ns, hmd_pose, synthesized: synthesized.is_some(), t0, ready, t1 };
        let info = |idr: bool| {
            sink.is_some_and(|s| s.headset().is_some()).then(|| video::FrameInfo {
                idr,
                render_pose: proto::Pose::from_matrix34(&hmd_pose),
                present_ns: frame.present_ns,
                foveation: p.requested.foveation,
            })
        };

        if p.encoder.pipelined() {
            // This frame was converted while the previous one encoded; that encode must be
            // finished before this one is submitted (they share the bitstream buffer).
            let finisher = p.finisher.get_or_insert_with(|| Finisher::new(self.sender.clone()));
            let previous = finisher.wait();
            if let Some((_, done)) = &previous {
                match &done.result {
                    Ok((bytes, _)) => p.encoder.finished(*bytes, done.idr),
                    Err(e) => {
                        if e.lost {
                            ctx.mark_lost();
                        }
                        self.torn |= e.torn;
                        return Err(e.message.clone());
                    }
                }
            }
            let pending = p.encoder.submit(ctx, p.converted)?;
            // The next convert signals the other semaphore: this encode may not have consumed
            // this one yet.
            std::mem::swap(&mut p.converted, &mut p.converted_spare);
            // Only over a USB cable, which carries nothing else: on Wi-Fi a frame in many small
            // parts would take more of the air than in one go.
            let usb = sink.and_then(HeadsetLink::headset).is_some_and(is_usb);
            let early = usb && p.encoder.written_in_order() && !self.torn;
            let job = FinishJob { info: info(pending.idr), pending, early, keep: self.dump.is_some() };
            p.finisher.as_mut().expect("created above").start(job, meta);
            if let Some((meta, done)) = previous {
                let Ok((bytes, kept)) = done.result else { unreachable!("returned above") };
                if let Some(bitstream) = &kept {
                    self.dump_frame(&meta, bitstream, done.idr);
                }
                self.count_frame(&meta, bytes, done.idr, done.encode, done.send_error);
            }
            return Ok(());
        }

        let (bitstream, idr) = p.encoder.encode(ctx, p.converted)?;
        let t2 = Instant::now();
        let info = info(idr);
        self.dump_frame(&meta, &bitstream, idr);
        let bytes = bitstream.len();
        let mut send_error = false;
        if let Some(info) = info {
            // A failure: the sender is still busy with the previous frame.
            send_error = self.sender.try_send(Outgoing::complete(info, bitstream)).is_err();
        }
        self.count_frame(&meta, bytes, idr, t2 - t1, send_error);
        Ok(())
    }

    /// Appends a frame to `--dump-video`'s file, with its render pose beside it.
    fn dump_frame(&mut self, meta: &FrameMeta, bitstream: &[u8], idr: bool) {
        if let Some(f) = &mut self.dump {
            if let Err(e) = f.write_all(bitstream) {
                log::error!("video: dump write failed: {e}");
                self.dump = None;
            }
            // Beside the stream: each frame's render pose, for checking labels against content.
            if let Some(poses) = &mut self.dump_poses {
                let p = proto::Pose::from_matrix34(&meta.hmd_pose);
                let _ = writeln!(
                    poses,
                    "{} {} {} {:?} {:?}",
                    self.stats_frames_total, meta.present_ns, idr as u8, p.orientation, p.position
                );
            }
            self.stats_frames_total += 1;
        }
    }

    /// Statistics: logged every 5 s, and handed to the statistics window every second.
    fn count_frame(&mut self, meta: &FrameMeta, bytes: usize, idr: bool, encode: Duration, send_error: bool) {
        self.stats.add(meta, bytes, idr, encode, send_error);
        self.window_stats.add(meta, bytes, idr, encode, send_error);
        if self.window_stats.elapsed() >= Duration::from_secs(1) {
            let max = self.shared.settings.lock().unwrap().bitrate_mbps;
            let fec = self.shared.sink.as_deref().map_or(0, HeadsetLink::fec_percent);
            let summary = self.window_stats.summary(self.bitrate_bps as f32 / 1e6, max, fec);
            let stats = self.shared.status.lock().unwrap().stats.clone();
            stats.lock().unwrap().encoder = Some(summary);
            self.window_stats = Stats::default();
        }
        let s = &self.stats;
        let elapsed = s.elapsed();
        if elapsed >= Duration::from_secs(5) {
            let n = s.frames.max(1);
            if let Some(p) = &mut self.pipeline {
                let (sig, pend, none) = std::mem::take(&mut p.fence_stats);
                log::info!("video: compositor write fences: {sig} already signalled, {pend} pending, {none} unavailable");
            }
            log::info!(
                "video: {:.1} fps, {:.1} Mbit/s, {:.0} KB/frame, waiting for SteamVR {:.2} ms (worst {:.2}), convert {:.2} ms (worst {:.2}), encode {:.2} ms, {} synthesized, {} skipped, {} send errors",
                s.frames as f64 / elapsed.as_secs_f64(),
                s.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6,
                s.bytes as f64 / n as f64 / 1e3,
                s.wait.as_secs_f64() * 1e3 / n as f64,
                s.max_wait.as_secs_f64() * 1e3,
                s.convert.as_secs_f64() * 1e3 / n as f64,
                s.max_convert.as_secs_f64() * 1e3,
                s.encode.as_secs_f64() * 1e3 / n as f64,
                s.synthesized,
                s.skipped,
                s.send_errors
            );
            self.stats = Stats::default();
        }
    }

    /// Drops the GPU state without touching a lost device: its objects are leaked, as
    /// destroying them while the GPU may still use them is undefined.
    fn abandon(&mut self) {
        std::mem::forget(self.pipeline.take());
        std::mem::forget(std::mem::take(&mut self.imports));
        self.ctx = None;
        self.failed = true;
    }

    fn shutdown(&mut self) {
        if self.ctx.as_ref().is_some_and(Context::is_lost) {
            self.abandon();
            return;
        }
        if let Some(ctx) = &self.ctx {
            ctx.wait_idle();
            if let Some(p) = self.pipeline.take() {
                p.destroy(ctx);
            }
            for (_, img) in self.imports.drain() {
                img.destroy(ctx);
            }
        }
        self.ctx = None;
    }
}

/// The GPU a selftest runs on. Linux: the one the driver streams from
/// ([`openlink_protocol::gpu::pick`], which `OPENLINK_RENDER_NODE` overrides). Windows: the
/// first GPU that can encode.
fn selftest_gpu() -> Result<u64> {
    #[cfg(target_os = "linux")]
    return Ok(openlink_protocol::gpu::pick()?.render_node);
    #[cfg(windows)]
    return Ok(0);
}

/// `openlink --encode-selftest WxH FRAMES [OUT [SOURCE.yuv [QP_RIGHT [MBPS]]]]`: drives the encoder alone (no
/// SteamVR) to debug Vulkan Video without the rest of the pipeline. The source is a scrolling
/// test pattern, identical in the left and right halves (so per-half quality can be compared);
/// SOURCE.yuv receives it as raw NV12 for `ffmpeg -lavfi psnr`. Where the encoder allows it, the
/// bitstream is taken in parts while it is being written, as when streaming over a USB cable.
pub fn selftest(args: &[String]) -> Result<()> {
    let size = args.first().ok_or("usage: --encode-selftest WxH FRAMES [OUT]")?;
    let (w, h) = size.split_once('x').ok_or("size must be WxH")?;
    let (width, height): (u32, u32) = (w.parse().map_err(|_| "bad width")?, h.parse().map_err(|_| "bad height")?);
    let frames: u32 = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(300);
    let mut out = args.get(2).map(std::fs::File::create).transpose().map_err(|e| e.to_string())?;
    let mut source_out = args.get(3).map(std::fs::File::create).transpose().map_err(|e| e.to_string())?;
    let ctx = Context::new(selftest_gpu()?)?;
    // QP_RIGHT: a quantization delta map adding that much QP to the right half, to check that
    // the implementation applies one (the halves' PSNR then differ).
    let qp_right: Option<f32> = args.get(4).and_then(|v| v.parse().ok()).filter(|v| *v != 0.0);
    let mbps: u64 = args.get(5).and_then(|v| v.parse().ok()).unwrap_or(200);
    let qp_offset = |x: u32, _y: u32| if x >= width / 2 { qp_right.unwrap_or(0.0) } else { 0.0 };
    let mut enc = encode::Encoder::new(
        &ctx,
        &encode::EncoderConfig {
            width,
            height,
            fps: 90.0,
            bitrate_bps: mbps * 1_000_000,
            highest_bps: mbps * 1_000_000,
            qp_offset: qp_right.is_some().then_some(&qp_offset as _),
        },
    )?;
    let d = &ctx.device;
    let pool = ctx.command_pool(ctx.compute_family)?;
    let cmd = ctx.command_buffer(pool)?;
    let fence = ctx.fence()?;
    let sem = ctx.semaphore()?;
    // Staging buffer for the pattern, coded size (the encoder's source image is coded size).
    let (cw, ch) = (enc.layout.coded_width as usize, enc.layout.coded_height as usize);
    let nv12_len = cw * ch * 3 / 2;
    // SAFETY: valid create info.
    let staging = check(
        unsafe {
            d.create_buffer(
                &avk::BufferCreateInfo::default().size(nv12_len as u64).usage(avk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )
        },
        "vkCreateBuffer (staging)",
    )?;
    let staging_mem =
        ctx.bind_buffer_memory(staging, avk::MemoryPropertyFlags::HOST_VISIBLE | avk::MemoryPropertyFlags::HOST_COHERENT)?;
    // SAFETY: host-visible memory we just bound, mapped whole.
    let staging_ptr = check(unsafe { d.map_memory(staging_mem, 0, avk::WHOLE_SIZE, avk::MemoryMapFlags::empty()) }, "vkMapMemory")?
        as *mut u8;
    let mut pattern = vec![0u8; nv12_len];
    // For the image the frame is written into, set per frame (`enc.src` alternates when
    // encodes are pipelined).
    let barrier_template = avk::ImageMemoryBarrier2::default()
        .subresource_range(color_range())
        .old_layout(avk::ImageLayout::UNDEFINED)
        .new_layout(avk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .dst_stage_mask(avk::PipelineStageFlags2::COPY)
        .dst_access_mask(avk::AccessFlags2::TRANSFER_WRITE);
    let t0 = Instant::now();
    let mut bytes = 0usize;
    // GPU encode time alone (the pattern is drawn on the CPU, which dominates the total).
    let mut encode_time = Duration::ZERO;
    // In parts: how much of the bitstream was out before its last part, and how long before the
    // encoder's fence it was complete.
    let (mut early_bytes, mut early_time) = (0, Duration::ZERO);
    let mut last_encode = Duration::ZERO;
    let result = (|| -> Result<()> {
        for i in 0..frames {
            // As after a lost frame, so the output shows how large a replacement IDR is.
            if i > 0 && i % 100 == 0 {
                enc.request_idr();
            }
            fill_pattern(&mut pattern, cw, ch, width as usize / 2, i);
            if let Some(f) = &mut source_out {
                f.write_all(&pattern).map_err(|e| e.to_string())?;
            }
            // SAFETY: our idle command buffer; valid handles; staging is not in use (we wait for
            // every submission).
            unsafe {
                std::ptr::copy_nonoverlapping(pattern.as_ptr(), staging_ptr, nv12_len);
                check(d.begin_command_buffer(cmd, &avk::CommandBufferBeginInfo::default()), "vkBeginCommandBuffer")?;
                let barrier = barrier_template.image(enc.src);
                d.cmd_pipeline_barrier2(cmd, &avk::DependencyInfo::default().image_memory_barriers(std::slice::from_ref(&barrier)));
                let plane = |aspect, offset: usize, w: usize, h: usize| avk::BufferImageCopy {
                    buffer_offset: offset as u64,
                    buffer_row_length: w as u32,
                    buffer_image_height: h as u32,
                    image_subresource: avk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                    image_offset: avk::Offset3D::default(),
                    image_extent: avk::Extent3D { width: w as u32, height: h as u32, depth: 1 },
                };
                d.cmd_copy_buffer_to_image(
                    cmd,
                    staging,
                    enc.src,
                    avk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[plane(avk::ImageAspectFlags::PLANE_0, 0, cw, ch), plane(avk::ImageAspectFlags::PLANE_1, cw * ch, cw / 2, ch / 2)],
                );
                check(d.end_command_buffer(cmd), "vkEndCommandBuffer")?;
                let (cmds, signal) = ([cmd], [sem]);
                let submit = avk::SubmitInfo::default().command_buffers(&cmds).signal_semaphores(&signal);
                check(d.queue_submit(ctx.compute_queue, &[submit], fence), "vkQueueSubmit (selftest)")?;
            }
            ctx.wait_fence(fence, "selftest prep")?;
            let te = Instant::now();
            let bs = if enc.written_in_order() {
                let pending = enc.submit(&ctx, sem)?;
                let idr = pending.idr;
                let (mut parts, mut before_last, mut complete) = (Vec::new(), 0, te);
                let bs = pending
                    .finish_in_parts(last_encode, |part| match part {
                        Some(part) => {
                            before_last = parts.len();
                            parts.extend_from_slice(part);
                        }
                        None => complete = Instant::now(),
                    })
                    .map_err(|e| format!("frame {i}: {}", e.message))?;
                last_encode = te.elapsed();
                if parts != bs {
                    return Err(format!("frame {i}: its parts are not the whole"));
                }
                early_bytes += before_last;
                early_time += complete.elapsed();
                enc.finished(bs.len(), idr);
                bs
            } else {
                enc.encode(&ctx, sem).map_err(|e| format!("frame {i}: {e}"))?.0
            };
            encode_time += te.elapsed();
            bytes += bs.len();
            if let Some(f) = &mut out {
                f.write_all(&bs).map_err(|e| e.to_string())?;
            }
            if i < 3 || (i + 1) % 100 == 0 {
                log::info!("selftest: frame {i}: {} bytes", bs.len());
            }
        }
        Ok(())
    })();
    let secs = t0.elapsed().as_secs_f64();
    log::info!(
        "selftest: {frames} frames in {secs:.2} s ({:.1} fps), {:.1} MB, encode {:.2} ms/frame",
        frames as f64 / secs,
        bytes as f64 / 1e6,
        encode_time.as_secs_f64() * 1e3 / frames.max(1) as f64
    );
    if early_bytes > 0 {
        log::info!(
            "selftest: read while it was written: {:.0}% before the last part, complete {:.2} ms before the fence",
            early_bytes as f64 * 100.0 / bytes as f64,
            early_time.as_secs_f64() * 1e3 / frames.max(1) as f64
        );
    }
    if ctx.is_lost() {
        std::mem::forget(enc);
        return result;
    }
    // SAFETY: idle device; our objects.
    unsafe {
        let _ = d.device_wait_idle();
        d.destroy_semaphore(sem, None);
        d.destroy_buffer(staging, None);
        d.free_memory(staging_mem, None);
        d.destroy_fence(fence, None);
        d.destroy_command_pool(pool, None);
    }
    enc.destroy(&ctx);
    result
}

/// `openlink --convert-selftest SOURCE.rgba SRC_WxH EYE_WxH OUT.gray [BAND]`: runs one eye-sized
/// picture through the converter (the downscale from SteamVR's render size to the encoded size)
/// and writes the left eye's luma (`EYE_W` x `EYE_H`, 8-bit limited range), to compare with an
/// ideal downscale (`ffmpeg ... -vf scale=...:flags=lanczos`) for sharpness. With `BAND`, the
/// picture is foveated as the setting of that percentage does, to time what a stream really
/// takes; what is written is then the squeezed eye.
pub fn convert_selftest(args: &[String]) -> Result<()> {
    let usage = "usage: --convert-selftest SOURCE.rgba SRC_WxH EYE_WxH OUT.gray [BAND]";
    let size = |s: Option<&String>| -> Result<(u32, u32)> {
        let (w, h) = s.ok_or(usage)?.split_once('x').ok_or(usage)?;
        Ok((w.parse().map_err(|_| usage)?, h.parse().map_err(|_| usage)?))
    };
    let source = std::fs::read(args.first().ok_or(usage)?).map_err(|e| e.to_string())?;
    let (sw, sh) = size(args.get(1))?;
    let (ew, eh) = size(args.get(2))?;
    let out_path = args.get(3).ok_or(usage)?;
    if source.len() != (sw * sh * 4) as usize {
        return Err(format!("{} bytes is not {sw}x{sh} RGBA", source.len()));
    }
    let ctx = Context::new(selftest_gpu()?)?;
    let d = &ctx.device;
    let band = args.get(4).map(|b| b.parse()).transpose().map_err(|_| usage)?;
    let stream = band.map(|band| {
        // About a Quest's field of view: only the size of the band depends on it.
        let fov = proto::Fov { angle_left: -0.94, angle_right: 0.7, angle_up: 0.77, angle_down: -0.96 };
        let mirrored = proto::Fov { angle_left: -fov.angle_right, angle_right: -fov.angle_left, ..fov };
        proto::StreamSize::new((ew, eh), &[fov, mirrored], 100, band)
    });
    let (ew, eh) = stream.map_or((ew, eh), |s| s.coded_eye_size());
    let (cw, ch) = (2 * ew, eh + eh % 2);
    let mut converter = convert::Converter::new(&ctx, cw, ch, ew, eh, stream.and_then(|s| s.foveation))?;
    let host = avk::MemoryPropertyFlags::HOST_VISIBLE | avk::MemoryPropertyFlags::HOST_COHERENT;
    // SAFETY: plain object creation, recording and submission on objects made here; the
    // device is idle before anything is destroyed.
    unsafe {
        let buffer = |size: usize, usage| -> Result<(avk::Buffer, avk::DeviceMemory, *mut u8)> {
            let b = check(
                d.create_buffer(&avk::BufferCreateInfo::default().size(size as u64).usage(usage), None),
                "vkCreateBuffer",
            )?;
            let m = ctx.bind_buffer_memory(b, host)?;
            let p = check(d.map_memory(m, 0, avk::WHOLE_SIZE, avk::MemoryMapFlags::empty()), "vkMapMemory")? as *mut u8;
            Ok((b, m, p))
        };
        let (up, up_mem, up_ptr) = buffer(source.len(), avk::BufferUsageFlags::TRANSFER_SRC)?;
        std::ptr::copy_nonoverlapping(source.as_ptr(), up_ptr, source.len());
        let (down, down_mem, down_ptr) = buffer((cw * ch) as usize, avk::BufferUsageFlags::TRANSFER_DST)?;
        let image_info = |format, usage| {
            avk::ImageCreateInfo::default()
                .image_type(avk::ImageType::TYPE_2D)
                .format(format)
                .mip_levels(1)
                .array_layers(1)
                .samples(avk::SampleCountFlags::TYPE_1)
                .tiling(avk::ImageTiling::OPTIMAL)
                .usage(usage)
                .initial_layout(avk::ImageLayout::UNDEFINED)
        };
        let src = check(
            d.create_image(
                &image_info(avk::Format::R8G8B8A8_UNORM, avk::ImageUsageFlags::SAMPLED | avk::ImageUsageFlags::TRANSFER_DST)
                    .extent(avk::Extent3D { width: sw, height: sh, depth: 1 }),
                None,
            ),
            "vkCreateImage (source)",
        )?;
        let src_mem = ctx.bind_image_memory(src, avk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        let src_view = check(
            d.create_image_view(
                &avk::ImageViewCreateInfo::default()
                    .image(src)
                    .view_type(avk::ImageViewType::TYPE_2D)
                    .format(avk::Format::R8G8B8A8_UNORM)
                    .subresource_range(color_range()),
                None,
            ),
            "vkCreateImageView (source)",
        )?;
        let nv12 = check(
            d.create_image(
                &image_info(avk::Format::G8_B8R8_2PLANE_420_UNORM, avk::ImageUsageFlags::TRANSFER_DST)
                    .extent(avk::Extent3D { width: cw, height: ch, depth: 1 }),
                None,
            ),
            "vkCreateImage (nv12)",
        )?;
        let nv12_mem = ctx.bind_image_memory(nv12, avk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        converter.bind_eyes(&ctx, src_view, src_view, None);

        let pool = ctx.command_pool(ctx.compute_family)?;
        let cmd = ctx.command_buffer(pool)?;
        let fence = ctx.fence()?;
        check(d.begin_command_buffer(cmd, &avk::CommandBufferBeginInfo::default()), "vkBeginCommandBuffer")?;
        let barrier = |image, old, new, src_stage, src_access, dst_stage, dst_access| {
            avk::ImageMemoryBarrier2::default()
                .image(image)
                .subresource_range(color_range())
                .old_layout(old)
                .new_layout(new)
                .src_stage_mask(src_stage)
                .src_access_mask(src_access)
                .dst_stage_mask(dst_stage)
                .dst_access_mask(dst_access)
        };
        let to_dst = [
            barrier(src, avk::ImageLayout::UNDEFINED, avk::ImageLayout::TRANSFER_DST_OPTIMAL, avk::PipelineStageFlags2::NONE, avk::AccessFlags2::NONE, avk::PipelineStageFlags2::COPY, avk::AccessFlags2::TRANSFER_WRITE),
            barrier(nv12, avk::ImageLayout::UNDEFINED, avk::ImageLayout::TRANSFER_DST_OPTIMAL, avk::PipelineStageFlags2::NONE, avk::AccessFlags2::NONE, avk::PipelineStageFlags2::COPY, avk::AccessFlags2::TRANSFER_WRITE),
        ];
        d.cmd_pipeline_barrier2(cmd, &avk::DependencyInfo::default().image_memory_barriers(&to_dst));
        d.cmd_copy_buffer_to_image(
            cmd,
            up,
            src,
            avk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[avk::BufferImageCopy {
                image_subresource: avk::ImageSubresourceLayers {
                    aspect_mask: avk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                image_extent: avk::Extent3D { width: sw, height: sh, depth: 1 },
                ..Default::default()
            }],
        );
        let to_read = [barrier(
            src,
            avk::ImageLayout::TRANSFER_DST_OPTIMAL,
            avk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            avk::PipelineStageFlags2::COPY,
            avk::AccessFlags2::TRANSFER_WRITE,
            avk::PipelineStageFlags2::COMPUTE_SHADER,
            avk::AccessFlags2::SHADER_SAMPLED_READ,
        )];
        d.cmd_pipeline_barrier2(cmd, &avk::DependencyInfo::default().image_memory_barriers(&to_read));
        converter.record(&ctx, cmd, [[0.0, 0.0, 1.0, 1.0]; 2], None, false, nv12);
        converter.record_luma_readback(&ctx, cmd, down);
        check(d.end_command_buffer(cmd), "vkEndCommandBuffer")?;
        let cmds = [cmd];
        check(d.queue_submit(ctx.compute_queue, &[avk::SubmitInfo::default().command_buffers(&cmds)], fence), "vkQueueSubmit")?;
        ctx.wait_fence(fence, "convert selftest")?;

        // The left eye, without the right one beside it.
        let luma = std::slice::from_raw_parts(down_ptr, (cw * ch) as usize);
        let mut out = Vec::with_capacity((ew * eh) as usize);
        for row in luma.chunks(cw as usize).take(eh as usize) {
            out.extend_from_slice(&row[..ew as usize]);
        }
        std::fs::write(out_path, &out).map_err(|e| e.to_string())?;
        log::info!("convert selftest: {sw}x{sh} -> {ew}x{eh} luma written to {out_path}");

        // GPU time of the conversion alone (both eyes), as the video thread runs it.
        const RUNS: u32 = 50;
        let t0 = Instant::now();
        for _ in 0..RUNS {
            check(d.reset_command_buffer(cmd, avk::CommandBufferResetFlags::empty()), "vkResetCommandBuffer")?;
            check(d.begin_command_buffer(cmd, &avk::CommandBufferBeginInfo::default()), "vkBeginCommandBuffer")?;
            converter.record(&ctx, cmd, [[0.0, 0.0, 1.0, 1.0]; 2], None, false, nv12);
            check(d.end_command_buffer(cmd), "vkEndCommandBuffer")?;
            check(d.queue_submit(ctx.compute_queue, &[avk::SubmitInfo::default().command_buffers(&cmds)], fence), "vkQueueSubmit")?;
            ctx.wait_fence(fence, "convert selftest")?;
        }
        log::info!("convert selftest: {:.2} ms per frame (both eyes)", t0.elapsed().as_secs_f64() * 1e3 / RUNS as f64);

        d.destroy_fence(fence, None);
        d.destroy_command_pool(pool, None);
        d.destroy_image_view(src_view, None);
        d.destroy_image(src, None);
        d.free_memory(src_mem, None);
        d.destroy_image(nv12, None);
        d.free_memory(nv12_mem, None);
        for (b, m) in [(up, up_mem), (down, down_mem)] {
            d.destroy_buffer(b, None);
            d.free_memory(m, None);
        }
    }
    converter.destroy(&ctx);
    Ok(())
}

/// `openlink --smooth-selftest PREVIOUS.rgba CURRENT.rgba SRC_WxH EYE_WxH OUT.gray [AHEAD]`:
/// motion smoothing alone, with the head still. Synthesizes the frame `AHEAD` (default 0.5) of
/// the interval past two eye-sized pictures and writes the left eye's luma like
/// `--convert-selftest`, to compare with what the game would have rendered.
pub fn smooth_selftest(args: &[String]) -> Result<()> {
    let usage = "usage: --smooth-selftest PREVIOUS.rgba CURRENT.rgba SRC_WxH EYE_WxH OUT.gray [AHEAD]";
    let size = |s: Option<&String>| -> Result<(u32, u32)> {
        let (w, h) = s.ok_or(usage)?.split_once('x').ok_or(usage)?;
        Ok((w.parse().map_err(|_| usage)?, h.parse().map_err(|_| usage)?))
    };
    let (sw, sh) = size(args.get(2))?;
    let (ew, eh) = size(args.get(3))?;
    let out_path = args.get(4).ok_or(usage)?;
    let ahead: f64 = args.get(5).map_or(Ok(0.5), |a| a.parse()).map_err(|_| usage)?;
    let mut sources = Vec::new();
    for path in &args[..2] {
        let source = std::fs::read(path).map_err(|e| e.to_string())?;
        if source.len() != (sw * sh * 4) as usize {
            return Err(format!("{path}: {} bytes is not {sw}x{sh} RGBA", source.len()));
        }
        sources.push(source);
    }
    let ctx = Context::new(selftest_gpu()?)?;
    let d = &ctx.device;
    let (cw, ch) = (2 * ew, eh + eh % 2);
    let mut converter = convert::Converter::new(&ctx, cw, ch, ew, eh, None)?;
    let mut motion = motion::Motion::new(&ctx, ew, eh)?;
    let t = Instant::now();
    motion.ready(true)?;
    log::info!("smooth selftest: shaders compiled in {:.0} ms (GPU drivers cache them)", t.elapsed().as_secs_f64() * 1e3);
    converter.bind_shift(&ctx, motion.shift_view());
    let pool = ctx.command_pool(ctx.compute_family)?;
    let cmd = ctx.command_buffer(pool)?;
    let fence = ctx.fence()?;
    // Records, submits and waits; returns how long the GPU took.
    let run = |record: &mut dyn FnMut()| -> Result<Duration> {
        // SAFETY: our own command buffer, idle between runs.
        unsafe {
            check(d.begin_command_buffer(cmd, &avk::CommandBufferBeginInfo::default()), "vkBeginCommandBuffer")?;
            record();
            check(d.end_command_buffer(cmd), "vkEndCommandBuffer")?;
            let cmds = [cmd];
            let t = Instant::now();
            check(d.queue_submit(ctx.compute_queue, &[avk::SubmitInfo::default().command_buffers(&cmds)], fence), "vkQueueSubmit")?;
            ctx.wait_fence(fence, "smooth selftest")?;
            Ok(t.elapsed())
        }
    };
    let host = avk::MemoryPropertyFlags::HOST_VISIBLE | avk::MemoryPropertyFlags::HOST_COHERENT;
    // SAFETY: plain object creation, recording and submission on objects made here; the
    // device is idle before anything is destroyed.
    unsafe {
        let buffer = |size: usize, usage| -> Result<(avk::Buffer, avk::DeviceMemory, *mut u8)> {
            let b = check(d.create_buffer(&avk::BufferCreateInfo::default().size(size as u64).usage(usage), None), "vkCreateBuffer")?;
            let m = ctx.bind_buffer_memory(b, host)?;
            let p = check(d.map_memory(m, 0, avk::WHOLE_SIZE, avk::MemoryMapFlags::empty()), "vkMapMemory")? as *mut u8;
            Ok((b, m, p))
        };
        let image = |format, usage, w, h| -> Result<(avk::Image, avk::DeviceMemory)> {
            let info = avk::ImageCreateInfo::default()
                .image_type(avk::ImageType::TYPE_2D)
                .format(format)
                .extent(avk::Extent3D { width: w, height: h, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(avk::SampleCountFlags::TYPE_1)
                .tiling(avk::ImageTiling::OPTIMAL)
                .usage(usage);
            let i = check(d.create_image(&info, None), "vkCreateImage")?;
            Ok((i, ctx.bind_image_memory(i, avk::MemoryPropertyFlags::DEVICE_LOCAL)?))
        };
        let layout = |image, old, new| {
            let all = avk::AccessFlags2::MEMORY_READ | avk::AccessFlags2::MEMORY_WRITE;
            let barrier = [avk::ImageMemoryBarrier2::default()
                .image(image)
                .subresource_range(color_range())
                .old_layout(old)
                .new_layout(new)
                .src_stage_mask(avk::PipelineStageFlags2::ALL_COMMANDS)
                .src_access_mask(all)
                .dst_stage_mask(avk::PipelineStageFlags2::ALL_COMMANDS)
                .dst_access_mask(all)];
            d.cmd_pipeline_barrier2(cmd, &avk::DependencyInfo::default().image_memory_barriers(&barrier));
        };
        let (undefined, to_write, to_read) =
            (avk::ImageLayout::UNDEFINED, avk::ImageLayout::TRANSFER_DST_OPTIMAL, avk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let (up, up_mem, up_ptr) = buffer(sources[0].len(), avk::BufferUsageFlags::TRANSFER_SRC)?;
        let (down, down_mem, down_ptr) = buffer((cw * ch) as usize, avk::BufferUsageFlags::TRANSFER_DST)?;
        let rgba = avk::Format::R8G8B8A8_UNORM;
        let (nv12, nv12_mem) = image(avk::Format::G8_B8R8_2PLANE_420_UNORM, avk::ImageUsageFlags::TRANSFER_DST, cw, ch)?;
        let (src, src_mem) = image(rgba, avk::ImageUsageFlags::SAMPLED | avk::ImageUsageFlags::TRANSFER_DST, sw, sh)?;
        let view_info = avk::ImageViewCreateInfo::default()
            .image(src)
            .view_type(avk::ImageViewType::TYPE_2D)
            .format(rgba)
            .subresource_range(color_range());
        let view = check(d.create_image_view(&view_info, None), "vkCreateImageView")?;
        converter.bind_eyes(&ctx, view, view, None);

        const INTERVAL_NS: i64 = 20_000_000;
        let whole = [[0.0, 0.0, 1.0, 1.0]; 2];
        let still = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
        for (i, source) in sources.iter().enumerate() {
            std::ptr::copy_nonoverlapping(source.as_ptr(), up_ptr, source.len());
            run(&mut || {
                layout(src, undefined, to_write);
                let region = avk::BufferImageCopy {
                    image_subresource: avk::ImageSubresourceLayers {
                        aspect_mask: avk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    image_extent: avk::Extent3D { width: sw, height: sh, depth: 1 },
                    ..Default::default()
                };
                d.cmd_copy_buffer_to_image(cmd, up, src, to_write, &[region]);
                layout(src, to_write, to_read);
            })?;
            let took = run(&mut || motion.record_frame(&ctx, cmd, [view; 2], whole, i as u64, i as i64 * INTERVAL_NS, still))?;
            log::info!("smooth selftest: kept frame {i} in {:.2} ms", took.as_secs_f64() * 1e3);
        }
        let left = proto::Fov { angle_left: -0.942, angle_right: 0.698, angle_up: 0.768, angle_down: -0.960 };
        let fov = [left, proto::Fov { angle_left: -left.angle_right, angle_right: -left.angle_left, ..left }];
        let mut made = false;
        let took = run(&mut || {
            layout(nv12, undefined, to_write);
            made = motion.record_shift(&ctx, cmd, &fov, INTERVAL_NS + (ahead * INTERVAL_NS as f64) as i64).is_some();
            converter.record(&ctx, cmd, whole, None, made, nv12);
            converter.record_luma_readback(&ctx, cmd, down);
        })?;
        log::info!("smooth selftest: synthesized: {made}, {:.2} ms with the convert and readback", took.as_secs_f64() * 1e3);
        let luma = std::slice::from_raw_parts(down_ptr, (cw * ch) as usize);
        let out: Vec<u8> = luma.chunks(cw as usize).take(eh as usize).flat_map(|row| &row[..ew as usize]).copied().collect();
        std::fs::write(out_path, &out).map_err(|e| e.to_string())?;

        d.destroy_fence(fence, None);
        d.destroy_command_pool(pool, None);
        d.destroy_image_view(view, None);
        for (i, m) in [(src, src_mem), (nv12, nv12_mem)] {
            d.destroy_image(i, None);
            d.free_memory(m, None);
        }
        for (b, m) in [(up, up_mem), (down, down_mem)] {
            d.destroy_buffer(b, None);
            d.free_memory(m, None);
        }
    }
    motion.destroy(&ctx);
    converter.destroy(&ctx);
    Ok(())
}

/// A detailed, moving NV12 test pattern whose left and right halves (each `half` pixels wide)
/// are identical: fine noise, edges and gradients scrolling diagonally.
fn fill_pattern(buf: &mut [u8], w: usize, h: usize, half: usize, frame: u32) {
    let hash = |x: u32, y: u32| {
        let mut v = x.wrapping_mul(0x9E37_79B1) ^ y.wrapping_mul(0x85EB_CA77);
        v ^= v >> 15;
        v = v.wrapping_mul(0x2C1B_3C6D);
        (v ^ (v >> 12)) as u8
    };
    let (dx, dy) = (frame * 3, frame * 2);
    for y in 0..h {
        for x in 0..w {
            let lx = (x % half) as u32 + dx;
            let ly = y as u32 + dy;
            let checker = if ((lx / 32) + (ly / 32)) % 2 == 0 { 40 } else { 0 };
            let ramp = ((lx % 256) / 4) as u8;
            let noise = hash(lx / 2, ly / 2) / 4;
            buf[y * w + x] = 60u8.saturating_add(checker).saturating_add(ramp).saturating_add(noise);
        }
    }
    let uv = &mut buf[w * h..];
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            let lx = ((2 * x) % half) as u32 + dx;
            let ly = (2 * y) as u32 + dy;
            uv[y * w + 2 * x] = 128u8.wrapping_add(((lx / 64) % 4 * 12) as u8);
            uv[y * w + 2 * x + 1] = 128u8.wrapping_sub(((ly / 64) % 4 * 12) as u8);
        }
    }
}
