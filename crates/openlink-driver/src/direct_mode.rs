//! `IVRDriverDirectModeComponent`: SteamVR's compositor renders into textures we own and hands
//! them to us every frame, instead of driving a physical display. This is how frames reach the
//! encoder, and on Linux it is also the only way the compositor starts at all for a headset
//! without a real (DRM-leasable) display.
//!
//! Linux: the driver allocates each texture as a dmabuf with GBM, using a DRM modifier the
//! compositor accepts, and hands it to SteamVR with `IVRIPCResourceManagerClient::ImportDmabuf`.
//! Because we chose the layout, the server can import the same dmabufs into its encoder
//! ([`crate::video`] passes the fds over). If GBM or the import is unavailable the textures are
//! allocated by SteamVR instead (`NewSharedVulkanImage`): the compositor still runs, but nothing
//! can be streamed.
//!
//! The driver also decides which texture of a swap set the compositor renders into next
//! (`GetNextSwapTextureSetIndex`), and skips textures the encoder has not released yet.
//!
//! Windows: the driver creates every swap texture (the compositor's and applications') as a
//! D3D11 texture with a legacy shared handle, which the server opens too; see [`platform`].
//!
//! Allocation and per-frame GPU sync are per platform ([`platform`]); choosing what to stream,
//! texture bookkeeping and vsync are shared.

use crate::host::host;
use crate::ovr::*;
use crate::smoothing::{vsync_to_fill, Smoothing};
use crate::video;
use openlink_protocol::time::monotonic_ns;
use openlink_protocol::video_ipc::{self as vipc, DriverVideoMsg, RawAttachment};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
#[path = "direct_mode/linux.rs"]
pub(crate) mod platform;
#[cfg(windows)]
#[path = "direct_mode/windows.rs"]
pub(crate) mod platform;

#[repr(C)]
pub struct DirectModeObj {
    vtable: &'static IVRDriverDirectModeComponent_Vtbl,
}

impl Default for DirectModeObj {
    fn default() -> Self {
        Self { vtable: &VTBL }
    }
}

static VTBL: IVRDriverDirectModeComponent_Vtbl = IVRDriverDirectModeComponent_Vtbl {
    CreateSwapTextureSet: create_swap_texture_set,
    DestroySwapTextureSet: destroy_swap_texture_set,
    DestroyAllSwapTextureSets: destroy_all_swap_texture_sets,
    GetNextSwapTextureSetIndex: get_next_swap_texture_set_index,
    SubmitLayer: submit_layer,
    Present: present,
    PostPresent: post_present,
    GetFrameTiming: get_frame_timing,
};

const SET_SIZE: usize = 3;

struct Texture {
    handle: SharedTextureHandle_t,
    mem: platform::TextureMem,
    /// Newest frame the server is still reading this texture for.
    busy: Option<u64>,
}

struct TextureSet {
    pid: u32,
    /// Allocated for SteamVR's compositor (rather than an application).
    compositor: bool,
    desc: SwapTextureSetDesc_t,
    drm_format: u32,
    textures: Vec<Texture>,
}

impl TextureSet {
    fn streamable(&self) -> bool {
        self.textures.iter().all(|t| t.mem.streamable())
    }

    /// The announcement for the server, and what rides along with it (Linux: the fds).
    fn announcement(&self, render_node: u64) -> Option<(vipc::TextureSet, Vec<RawAttachment>)> {
        if !self.streamable() {
            return None;
        }
        let mut attachments = Vec::new();
        let textures = self.textures.iter().map(|t| t.mem.describe(t.handle, &mut attachments)).collect();
        let set = vipc::TextureSet {
            render_node,
            width: self.desc.nWidth,
            height: self.desc.nHeight,
            drm_format: self.drm_format,
            modifier: self.textures[0].mem.modifier(),
            vk_format: self.desc.nFormat,
            textures,
        };
        Some((set, attachments))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CompositorStats {
    pub presents_per_s: f32,
    pub layers_per_frame: f32,
    pub width: u32,
    pub height: u32,
    pub vk_format: u32,
    pub frames_sent: u64,
    /// Times every texture of a set was still held by the encoder.
    pub starved: u64,
}

struct Compositor {
    last_layer_shape: Option<Vec<bool>>,
    sets: Vec<TextureSet>,
    pending: Vec<[SubmitLayerPerEye_t; 2]>,
    presents: VecDeque<Instant>,
    layer_counts: VecDeque<usize>,
    last_log: Option<Instant>,
    gpu: platform::Gpu,
    next_frame_id: u64,
    frames_sent: u64,
    starved: u64,
    /// Texture of the last streamed frame's left eye, and how many presents brought a new one
    /// (a new frame from the game or compositor) versus repeated the last.
    last_texture: SharedTextureHandle_t,
    new_content: u32,
    repeated_content: u32,
    /// Running totals for the statistics ([`counters`]).
    totals: Counters,
    /// Vsync count at the last present, the last vsync interval that held more than one
    /// present, and how many consecutive intervals did (see [`PACE_PRESENTS`]).
    last_present_vsync: u64,
    doubled_vsync: u64,
    doubled_streak: u32,
    /// The game's last frame, to be sent again for the vsyncs it leaves out (motion smoothing).
    last_game: Option<GameFrame>,
}

/// A frame of the game's as it was streamed ([`send_frame`]'s arguments).
#[derive(Clone, Copy)]
struct GameFrame {
    base: [SubmitLayerPerEye_t; 2],
    overlay: Option<[SubmitLayerPerEye_t; 2]>,
    content: u64,
    /// The vsync it is for.
    slot_ns: i64,
}

impl Default for Compositor {
    fn default() -> Self {
        Self {
            last_layer_shape: None,
            last_texture: 0,
            new_content: 0,
            repeated_content: 0,
            totals: Counters::default(),
            last_present_vsync: 0,
            doubled_vsync: 0,
            doubled_streak: 0,
            last_game: None,
            sets: Vec::new(),
            pending: Vec::new(),
            presents: VecDeque::new(),
            layer_counts: VecDeque::new(),
            last_log: None,
            gpu: platform::Gpu::default(),
            next_frame_id: 1,
            frames_sent: 0,
            starved: 0,
        }
    }
}

static COMPOSITOR: Mutex<Option<Compositor>> = Mutex::new(None);

/// Lock order: `COMPOSITOR` before `video`'s channel.
fn with<R>(f: impl FnOnce(&mut Compositor) -> R) -> R {
    let mut g = COMPOSITOR.lock().unwrap();
    f(g.get_or_insert_with(Compositor::default))
}

/// Running totals since the driver started, for rates over the statistics' period.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counters {
    pub presents: u64,
    /// Presents whose streamed layer was a new picture, and those that repeated the last one.
    pub new: u64,
    pub repeated: u64,
    pub frames_sent: u64,
    pub starved: u64,
}

pub fn counters() -> Counters {
    with(|c| Counters { frames_sent: c.frames_sent, starved: c.starved, ..c.totals })
}

/// Whether `PostPresent` holds the compositor until vsync, the running application's
/// throttling (frames skipped per frame), and whether that is for motion smoothing.
pub fn pacing() -> (bool, u32, bool) {
    let chosen = FRAMES_TO_THROTTLE.load(Ordering::Acquire);
    let halved = SMOOTHING.lock().unwrap().halves();
    (PACE_PRESENTS.load(Ordering::Acquire), chosen.max(halved as u32), halved && chosen == 0)
}

/// Motion smoothing, as SteamVR's settings ask for it. Locked after `COMPOSITOR`, if both are.
static SMOOTHING: Mutex<Smoothing> = Mutex::new(Smoothing::new());

/// Whether the desktop app's motion smoothing setting is on. Until it says so, it is off.
static ALLOW_SMOOTHING: AtomicBool = AtomicBool::new(false);

/// Takes the desktop app's motion smoothing setting; SteamVR's is looked at only while it is on.
pub fn allow_smoothing(on: bool) {
    ALLOW_SMOOTHING.store(on, Ordering::Release);
}

/// The game's frame time lately, from SteamVR's frame timing: decides with the missed frames
/// whether motion smoothing holds it at half rate.
pub fn note_game_cost(ms: f32) {
    let period = VSYNC_PERIOD_NS.load(Ordering::Acquire);
    if period > 0 {
        SMOOTHING.lock().unwrap().cost(ms * 1e6 / period as f32, Instant::now());
    }
}

/// Tells motion smoothing about a present of `base`. Returns what the server needs to
/// synthesize the frames the game misses ([`DriverVideoMsg::Frame`]'s `smooth_content`).
fn smooth(content: u64, repeat: bool, game: bool, now: Instant) -> Option<u64> {
    let mut s = SMOOTHING.lock().unwrap();
    if !game {
        s.reset();
        return None;
    }
    if s.present(repeat, now) {
        if s.halves() {
            log::info!("motion smoothing: the game does not keep up; half rate, every other frame synthesized");
        } else {
            log::info!("motion smoothing: the game keeps up again; full rate");
        }
    }
    s.enabled().then_some(content)
}

/// How many vsyncs apart the game's frames are meant to be, and whether motion smoothing has
/// the driver hold them that far apart ([`Smoothing::halves`], and whether it overruns).
/// SteamVR's own throttling paces the game without the driver.
fn game_pace() -> (u32, Option<bool>) {
    let s = SMOOTHING.lock().unwrap();
    let held = s.halves().then(|| s.overruns());
    (1 + FRAMES_TO_THROTTLE.load(Ordering::Acquire).max(held.is_some() as u32), held)
}

/// At each vsync, with motion smoothing on: if the game has no frame for this vsync or leaves
/// out the next one, sends its last frame again for it, from which the server synthesizes one.
fn fill_vsync(vsync_ns: i64, period: i64) {
    if !SMOOTHING.lock().unwrap().enabled() {
        return;
    }
    with(|c| {
        let Some(last) = c.last_game else { return };
        let sent = LAST_SLOT_NS.load(Ordering::Acquire);
        let (every, held) = game_pace();
        let Some(slot) = vsync_to_fill(vsync_ns, period, last.slot_ns, sent, every) else { return };
        if every == 1 || held.is_some() {
            // Left out although the game runs at full rate (or is held, where it only looks at
            // whether it fits again).
            smooth(last.content, true, true, Instant::now());
        }
        LAST_SLOT_NS.store(slot, Ordering::Release);
        // No sync texture: the compositor finished with these textures when they were first sent,
        // and is given them back only after two newer frames.
        send_frame(c, &last.base, last.overlay.as_ref(), slot, Some(last.content), 0);
    })
}

pub fn stats() -> CompositorStats {
    with(|c| {
        let window = Duration::from_secs(1);
        let now = Instant::now();
        let n = c.presents.iter().filter(|t| now - **t <= window).count();
        let set = c.sets.last();
        CompositorStats {
            presents_per_s: n as f32,
            layers_per_frame: if c.layer_counts.is_empty() {
                0.0
            } else {
                c.layer_counts.iter().sum::<usize>() as f32 / c.layer_counts.len() as f32
            },
            width: set.map_or(0, |s| s.desc.nWidth),
            height: set.map_or(0, |s| s.desc.nHeight),
            vk_format: set.map_or(0, |s| s.desc.nFormat),
            frames_sent: c.frames_sent,
            starved: c.starved,
        }
    })
}

/// Called by [`crate::video`] when the server connects: `send` gets the platform's setup
/// messages and every current set, then `publish` runs, all under the compositor lock, so a set
/// created meanwhile is either in the announcement or sent through the published channel,
/// never neither.
pub(crate) fn announce_all(send: &mut dyn FnMut(&DriverVideoMsg, &[RawAttachment]), publish: impl FnOnce()) {
    with(|c| {
        for msg in c.gpu.connect_messages() {
            send(&msg, &[]);
        }
        let rdev = c.gpu.render_node();
        for s in &mut c.sets {
            s.textures.iter_mut().for_each(|t| t.busy = None);
            if let Some((set, attachments)) = s.announcement(rdev) {
                send(&DriverVideoMsg::TextureSet(set), &attachments);
            }
        }
        publish();
    })
}

/// Windows: creates the D3D11 device, returning the adapter SteamVR must render on.
#[cfg(windows)]
pub(crate) fn adapter_luid() -> Option<u64> {
    with(|c| c.gpu.init())
}

/// Linux: the GPU SteamVR must render on, the one the textures are allocated on (see
/// [`platform::adapter_id`]).
#[cfg(target_os = "linux")]
pub(crate) fn adapter_luid() -> Option<u64> {
    platform::adapter_id()
}

/// The server finished with `frame_id` (and every frame before it).
pub(crate) fn release(frame_id: u64) {
    with(|c| {
        for t in c.sets.iter_mut().flat_map(|s| &mut s.textures) {
            if t.busy.is_some_and(|b| b <= frame_id) {
                t.busy = None;
            }
        }
    })
}

/// The server went away: nothing is held any more.
pub(crate) fn release_all() {
    with(|c| {
        for t in c.sets.iter_mut().flat_map(|s| &mut s.textures) {
            t.busy = None;
        }
    })
}

unsafe extern "C" fn create_swap_texture_set(
    _this: *mut c_void,
    pid: u32,
    desc: *const SwapTextureSetDesc_t,
    out: *mut SwapTextureSet_t,
) {
    crate::guard((), || {
        let desc = *desc;
        *out = SwapTextureSet_t::default();
        with(|c| {
            let Some((drm_format, textures)) = c.gpu.create(pid, &desc) else {
                log::error!(
                    "cannot allocate swap textures {}x{} format {} (pid {pid})",
                    desc.nWidth,
                    desc.nHeight,
                    desc.nFormat
                );
                return;
            };
            let textures = textures.into_iter().map(|(handle, mem)| Texture { handle, mem, busy: None }).collect();
            let set = TextureSet { pid, compositor: platform::is_compositor(pid), desc, drm_format, textures };
            log::info!(
                "swap texture set for pid {pid}: {}x{} format {} -> {:x?} ({})",
                desc.nWidth,
                desc.nHeight,
                desc.nFormat,
                set.textures.iter().map(|t| t.handle).collect::<Vec<_>>(),
                set.textures[0].mem.kind(set.streamable())
            );
            for (dst, t) in (*out).rSharedTextureHandles.iter_mut().zip(&set.textures) {
                *dst = t.handle;
            }
            if let Some((ann, attachments)) = set.announcement(c.gpu.render_node()) {
                video::send_set(&ann, &attachments);
            }
            c.sets.push(set);
        })
    })
}

fn remove_sets(pred: impl Fn(&TextureSet) -> bool) {
    with(|c| {
        let (gone, keep): (Vec<_>, Vec<_>) = c.sets.drain(..).partition(|s| pred(s));
        c.sets = keep;
        if gone.is_empty() {
            return;
        }
        let handles: Vec<u64> = gone.iter().flat_map(|s| s.textures.iter().map(|t| t.handle)).collect();
        log::info!("releasing swap textures {handles:x?}");
        video::send_destroyed(handles);
        // Dropping the textures' memory closes our references (Linux: fds); the server and
        // SteamVR hold their own.
        c.gpu.release(gone.iter().flat_map(|s| s.textures.iter().map(|t| t.handle)));
    })
}

unsafe extern "C" fn destroy_swap_texture_set(_this: *mut c_void, handle: SharedTextureHandle_t) {
    crate::guard((), || remove_sets(|s| s.textures.iter().any(|t| t.handle == handle)))
}

unsafe extern "C" fn destroy_all_swap_texture_sets(_this: *mut c_void, pid: u32) {
    crate::guard((), || remove_sets(|s| s.pid == pid))
}

unsafe extern "C" fn get_next_swap_texture_set_index(
    _this: *mut c_void,
    handles: *const SharedTextureHandle_t,
    indices: *mut [u32; 2],
) {
    crate::guard((), || {
        let handles = std::slice::from_raw_parts(handles, 2);
        let idx = &mut *indices;
        with(|c| {
            for eye in 0..2 {
                let cur = idx[eye] as usize % SET_SIZE;
                let Some(set) = c.sets.iter().find(|s| s.textures.iter().any(|t| t.handle == handles[eye])) else {
                    idx[eye] = ((cur + 1) % SET_SIZE) as u32;
                    continue;
                };
                let free = (1..SET_SIZE)
                    .map(|k| (cur + k) % SET_SIZE)
                    .find(|&i| set.textures[i].busy.is_none());
                idx[eye] = match free {
                    Some(i) => i as u32,
                    None => {
                        // Every other texture is still being encoded; overwriting one tears that
                        // frame, which beats stalling the compositor.
                        c.starved += 1;
                        ((cur + 1) % SET_SIZE) as u32
                    }
                };
            }
        })
    })
}

unsafe extern "C" fn submit_layer(_this: *mut c_void, per_eye: *const [SubmitLayerPerEye_t; 2]) {
    let layer = *per_eye;
    with(|c| c.pending.push(layer));
}

/// Hands the base layer of the frame to the server, with SteamVR's own layer to draw over it
/// (dashboard, laser, overlays) when the base is an application's, marking their textures busy.
fn send_frame(
    c: &mut Compositor,
    base: &[SubmitLayerPerEye_t; 2],
    overlay: Option<&[SubmitLayerPerEye_t; 2]>,
    vsync_ns: i64,
    smooth_content: Option<u64>,
    sync_texture: SharedTextureHandle_t,
) {
    let streamable = |h: SharedTextureHandle_t| {
        c.sets.iter().any(|s| s.streamable() && s.textures.iter().any(|t| t.handle == h))
    };
    if !base.iter().all(|e| streamable(e.hTexture)) {
        return;
    }
    let frame_id = c.next_frame_id;
    let eye = |e: &SubmitLayerPerEye_t| vipc::EyeLayer {
        texture: e.hTexture,
        bounds: [e.bounds.uMin, e.bounds.vMin, e.bounds.uMax, e.bounds.vMax],
    };
    let msg = vipc::DriverVideoMsg::Frame {
        frame_id,
        eyes: [eye(&base[0]), eye(&base[1])],
        overlay: overlay.map(|o| [eye(&o[0]), eye(&o[1])]),
        // Each layer reports the pose it was rendered with, SteamVR's own too. Measured with the
        // mock headset's yaw (SteamVR 2.19.7, RTX 4060 on Linux): SteamVR's layer, the dashboard
        // in the void or over a dimmed game, moved with its reported pose to within 0.7 ms.
        // Labelling it with the pose one frame later instead, as the first headset sessions in
        // November had measured it needed, put it 11 ms (one frame) off: it swam with head
        // motion, as reported on Windows as well. (Over a focused game, SteamVR's layer holds
        // only overlays, reports the game's pose and is blended into the game's frame.)
        hmd_pose: base[0].mHmdPose,
        present_ns: vsync_ns,
        smooth_content,
    };
    // Windows: the server's reads wait for the compositor's writes through a fence signalled
    // here. Linux: nothing to do (implicit dmabuf fences).
    if !c.gpu.frame_ready(sync_texture, frame_id) {
        return;
    }
    if !video::send_frame(&msg) {
        return;
    }
    c.next_frame_id += 1;
    c.frames_sent += 1;
    for t in c.sets.iter_mut().flat_map(|s| &mut s.textures) {
        if base.iter().chain(overlay.into_iter().flatten()).any(|e| e.hTexture == t.handle) {
            t.busy = Some(frame_id);
        }
    }
}

unsafe extern "C" fn present(_this: *mut c_void, sync_texture: SharedTextureHandle_t) {
    crate::guard((), || {
        let now = Instant::now();
        // Taken first, so waiting for the lock does not move the frame to another vsync.
        let now_ns = monotonic_ns();
        let should_log = with(|c| {
            let layers = std::mem::take(&mut c.pending);
            // Stream the first layer we can read (an application's own layer uses textures
            // SteamVR allocated, which we cannot).
            let streamable = |h: SharedTextureHandle_t| {
                c.sets.iter().any(|s| s.streamable() && s.textures.iter().any(|t| t.handle == h))
            };
            // Diagnostics: log the layer layout whenever it changes.
            let layout: Vec<(u64, u64, bool)> =
                layers.iter().map(|l| (l[0].hTexture >> 32, l[1].hTexture >> 32, streamable(l[0].hTexture))).collect();
            let shape: Vec<bool> = layout.iter().map(|l| l.2).collect();
            if c.last_layer_shape.as_ref() != Some(&shape) {
                log::info!("layers this frame (left/right texture index, streamable): {layout:x?}");
                c.last_layer_shape = Some(shape);
            }
            // The scene is the largest application layer. Applications also submit small extra
            // layers (Beat Saber a 16x16 one), and the compositor's own layer then holds only
            // overlays: streaming "the first readable layer" showed those, every few frames.
            // Without an application, the compositor's layer is the scene.
            let area = |s: &TextureSet| s.desc.nWidth as u64 * s.desc.nHeight as u64;
            let eye_area = c.sets.iter().filter(|s| s.compositor).map(area).max().unwrap_or(0);
            let rank = |h: SharedTextureHandle_t| {
                c.sets.iter().find(|s| s.textures.iter().any(|t| t.handle == h)).map_or((false, 0), |s| {
                    // An application layer is the scene only if it is eye-sized (a game's
                    // placeholder layers while it loads are tiny).
                    (!s.compositor && area(s) * 4 >= eye_area, area(s))
                })
            };
            let base = layers
                .iter()
                .filter(|l| l.iter().all(|e| streamable(e.hTexture)))
                .max_by_key(|l| rank(l[0].hTexture));
            if base.is_none() {
                claim_slot(now_ns, None);
                c.last_game = None;
            }
            if let Some(base) = base {
                let repeat = base[0].hTexture == c.last_texture;
                if repeat {
                    c.repeated_content += 1;
                    c.totals.repeated += 1;
                } else {
                    c.new_content += 1;
                    c.totals.new += 1;
                    c.last_texture = base[0].hTexture;
                }
                // SteamVR's own layer, over an application's scene. Without an application it
                // is the scene itself, and is not drawn twice.
                let is_compositor = |l: &[SubmitLayerPerEye_t; 2]| {
                    c.sets.iter().any(|s| s.compositor && s.textures.iter().any(|t| t.handle == l[0].hTexture))
                };
                let overlay = if is_compositor(base) {
                    None
                } else {
                    layers
                        .iter()
                        .filter(|l| is_compositor(l) && l.iter().all(|e| streamable(e.hTexture)))
                        .max_by_key(|l| rank(l[0].hTexture).1)
                };
                let game = !is_compositor(base);
                let smooth_content = smooth(c.totals.new, repeat, game, now);
                // The vsync this frame is for: its stamp, the pacing and the diagnostics agree
                // on it. A game held at half rate gets every other one.
                let after = c.last_game.filter(|_| game && !repeat && game_pace().1.is_some()).map(|g| g.slot_ns);
                let slot = claim_slot(now_ns, after);
                if !game {
                    c.last_game = None;
                } else if !repeat {
                    let (base, overlay) = (*base, overlay.copied());
                    c.last_game = Some(GameFrame { base, overlay, content: c.totals.new, slot_ns: slot });
                }
                send_frame(c, base, overlay, slot, smooth_content, sync_texture);
            }
            c.layer_counts.push_back(layers.len());
            c.presents.push_back(now);
            c.totals.presents += 1;
            pace_check(c);
            while c.presents.len() > 512 {
                c.presents.pop_front();
            }
            while c.layer_counts.len() > 128 {
                c.layer_counts.pop_front();
            }
            let due = c.last_log.is_none_or(|t| now - t > Duration::from_secs(5));
            if due {
                if let Some(t) = c.last_log {
                    let secs = (now - t).as_secs_f32();
                    log::info!(
                        "content: {:.1} new frames/s, {:.1} repeats/s (the streamed layer's texture unchanged since the last present)",
                        c.new_content as f32 / secs,
                        c.repeated_content as f32 / secs
                    );
                    log_vsync_diag(secs);
                }
                (c.new_content, c.repeated_content) = (0, 0);
                c.last_log = Some(now);
            }
            due
        });
        if should_log {
            let s = stats();
            log::info!(
                "compositor: {:.0} presents/s, {:.1} layers/frame, {}x{} format {}, {} frames to encoder, {} starved",
                s.presents_per_s,
                s.layers_per_frame,
                s.width,
                s.height,
                s.vk_format,
                s.frames_sent,
                s.starved
            );
        }
    })
}

/// The running application's per-app "Throttling Behavior" in SteamVR's video settings, as
/// `PostPresent` last gave it: vsyncs the application skips between frames, and frames of
/// additional prediction.
static FRAMES_TO_THROTTLE: AtomicU32 = AtomicU32::new(0);
static FRAMES_TO_PREDICT: AtomicU32 = AtomicU32::new(0);

/// Called after every `Present` with the running application's throttling choice (enabled by
/// `Prop_Hmd_SupportsAppThrottling_Bool`). Throttling and prediction themselves are SteamVR's:
/// the driver acknowledges them in `GetFrameTiming`, and the compositor then paces the
/// application every (1 + throttle)th vsync and predicts its poses that many frames further.
/// It is also where the driver holds an unpaced compositor until vsync ([`PACE_PRESENTS`]).
unsafe extern "C" fn post_present(_this: *mut c_void, throttling: *const Throttling_t) {
    crate::guard((), || {
        wait_for_vsync();
        hold_game();
        // SAFETY: SteamVR passes a valid pointer, or null.
        let Some(t) = (unsafe { throttling.as_ref() }) else { return };
        let throttle = t.nFramesToThrottle.min(0xF);
        let predict = t.nAdditionalFramesToPredict.min(0xF);
        let old = (FRAMES_TO_THROTTLE.swap(throttle, Ordering::AcqRel), FRAMES_TO_PREDICT.swap(predict, Ordering::AcqRel));
        if old != (throttle, predict) {
            log::info!(
                "application throttling: {throttle} frame(s) skipped per frame, {predict} frame(s) of additional prediction"
            );
        }
    })
}

/// Takes the user's motion smoothing choice from the reprojection flags, where SteamVR puts it,
/// and replaces it with what the driver applies: the throttle and prediction counts from
/// `PostPresent`, or motion smoothing's if those are higher (for SteamVR's frame timing graph
/// and pose prediction; the holding back itself is [`hold_game`]'s). (Its bits overlap the throttle
/// mask: left in place, as the header warns, they would be read as throttling.)
unsafe extern "C" fn get_frame_timing(_this: *mut c_void, timing: *mut DriverDirectMode_FrameTiming) {
    crate::guard((), || {
        // SAFETY: SteamVR passes a valid pointer, or null.
        let Some(t) = (unsafe { timing.as_mut() }) else { return };
        let allowed = ALLOW_SMOOTHING.load(Ordering::Acquire);
        let mut s = SMOOTHING.lock().unwrap();
        // With the desktop app's setting off, as if it were off in SteamVR too.
        if s.set_flags(if allowed { t.m_nReprojectionFlags } else { 0 }) {
            log::info!("motion smoothing: {} (flags {:#x})", if s.enabled() { "on" } else { "off" }, t.m_nReprojectionFlags);
        }
        let throttle = FRAMES_TO_THROTTLE.load(Ordering::Acquire).max(s.halves() as u32);
        // A game that takes more than one vsync per frame is shown one later than at full rate.
        let predict = FRAMES_TO_PREDICT.load(Ordering::Acquire).max(s.overruns() as u32);
        t.m_nReprojectionFlags =
            (predict << 4 & VRCompositor_PredictionMask) | (throttle << 8 & VRCompositor_ThrottleMask);
        if s.enabled() && s.halves() {
            t.m_nReprojectionFlags |= VRCompositor_ReprojectionMotion;
        }
    })
}

/// Vsync events sent so far, to spot a compositor presenting more than once per vsync.
static VSYNC_COUNT: Mutex<u64> = Mutex::new(0);
/// Whether `PostPresent` holds the compositor until the vsync its frame is for.
///
/// In driver direct mode SteamVR's compositor has no display to wait on: the header says
/// `PostPresent` is there "to allow driver to take more time until vsync". The vsync events
/// (`DriverDirectModeSendsVsyncEvents`) only tell it when vsync was. Whether the compositor
/// then waits for the next one is not ours to decide: on an RX 6800 (Windows and Linux) it
/// presented once per vsync without the driver blocking, but on an RTX 4060 Laptop GPU
/// (NVIDIA 596.49, Windows) it ran unpaced at 230 presents/s, as fast as it could render,
/// and the encoder spent its time on frames the headset then dropped. So the driver blocks
/// only once it sees the compositor running unpaced (several vsync intervals in a row with
/// more than one present), and a compositor that paces itself never waits here.
static PACE_PRESENTS: AtomicBool = AtomicBool::new(false);
/// Consecutive vsync intervals with more than one present before `PostPresent` paces.
const UNPACED_INTERVALS: u32 = 10;

/// Called by `Present` (under the compositor lock): notes the vsync the frame is for and
/// whether the compositor is running faster than vsync.
fn pace_check(c: &mut Compositor) {
    let vsync = *VSYNC_COUNT.lock().unwrap();
    if vsync == 0 {
        return;
    }
    if vsync == c.last_present_vsync && vsync != c.doubled_vsync {
        // A second present in this interval; a streak runs over consecutive intervals.
        c.doubled_streak = if c.doubled_vsync + 1 == vsync { c.doubled_streak + 1 } else { 1 };
        c.doubled_vsync = vsync;
        if c.doubled_streak >= UNPACED_INTERVALS && !PACE_PRESENTS.swap(true, Ordering::AcqRel) {
            log::info!(
                "the compositor presents more than once per vsync ({} intervals in a row); PostPresent now holds it until vsync",
                c.doubled_streak
            );
        }
    }
    c.last_present_vsync = vsync;
}

/// Picks the vsync a present at `now_ns` is for, which the frame is stamped with and
/// `PostPresent` holds the compositor until: the next one, unless (once pacing) the previous
/// present already took it, so one frame goes out per vsync. Half a period of slack absorbs
/// the headset's phase shifts of the vsync thread. Also counts the vsyncs that passed without
/// a present, for the log.
///
/// `after`: the vsync of the game's last frame, when motion smoothing holds it at half rate;
/// this one is then for two vsyncs later at the earliest.
fn claim_slot(now_ns: i64, after: Option<i64>) -> i64 {
    let period = VSYNC_PERIOD_NS.load(Ordering::Acquire);
    let mut slot = target_vsync_ns(now_ns);
    if period <= 0 {
        return slot;
    }
    let last = LAST_SLOT_NS.load(Ordering::Acquire);
    if PACE_PRESENTS.load(Ordering::Acquire) {
        while slot < last + period / 2 {
            slot += period;
        }
    }
    // (Further ahead than that, the game's last frame is from before the vsync thread moved.)
    if let Some(after) = after.filter(|&a| a < slot + period) {
        while slot < after + period * 3 / 2 {
            slot += period;
        }
    }
    LAST_SLOT_NS.store(slot, Ordering::Release);
    let mut d = DIAG.lock().unwrap();
    if last != 0 && slot - last > period * 3 / 2 {
        // Vsyncs that passed without a present: frames the headset never gets.
        d.missed_slots += ((slot - last + period / 2) / period - 1) as u64;
        d.gaps += 1;
    }
    let lead = slot - now_ns;
    d.lead_sum_ns += lead;
    d.lead_n += 1;
    d.lead_min_ns = if d.lead_n == 1 { lead } else { d.lead_min_ns.min(lead) };
    slot
}

/// Diagnostics of the vsync pacing over the last log period (see [`log_vsync_diag`]): whether
/// frames are lost because the vsync thread wakes late, because the compositor misses vsyncs,
/// or because `PostPresent` holds it for longer than one interval.
#[derive(Default)]
struct VsyncDiag {
    /// Vsync events sent, those sent more than 1 ms late, and the latest one.
    ticks: u64,
    late_ticks: u64,
    late_max_ns: i64,
    /// Phase corrections from the headset: how many and their sum (+ = later).
    shifts: u64,
    shift_sum_ns: i64,
    /// Vsyncs without a present, and the runs of them.
    missed_slots: u64,
    gaps: u64,
    /// How long before the vsync it is for each present came (negative: after it).
    lead_sum_ns: i64,
    lead_n: u64,
    lead_min_ns: i64,
    /// `PostPresent` waits: how many, their total and longest, and those that hit the timeout.
    waits: u64,
    wait_sum_ns: i64,
    wait_max_ns: i64,
    wait_timeouts: u64,
}

static DIAG: Mutex<VsyncDiag> = Mutex::new(VsyncDiag {
    ticks: 0,
    late_ticks: 0,
    late_max_ns: 0,
    shifts: 0,
    shift_sum_ns: 0,
    missed_slots: 0,
    gaps: 0,
    lead_sum_ns: 0,
    lead_n: 0,
    lead_min_ns: 0,
    waits: 0,
    wait_sum_ns: 0,
    wait_max_ns: 0,
    wait_timeouts: 0,
});

/// Logs the pacing diagnostics gathered over `secs` seconds and starts a new period.
fn log_vsync_diag(secs: f32) {
    let d = std::mem::take(&mut *DIAG.lock().unwrap());
    let ms = |ns: i64| ns as f64 / 1e6;
    log::info!(
        "vsync: {:.1} ticks/s ({} more than 1 ms late, latest {:.2} ms; {} headset shifts, {:+.2} ms in all); \
         {} vsyncs without a present in {} gaps; present {:.2} ms before its vsync on average, {:.2} least; \
         PostPresent held {} times, {:.2} ms average, {:.2} max, {} timed out",
        d.ticks as f32 / secs,
        d.late_ticks,
        ms(d.late_max_ns),
        d.shifts,
        ms(d.shift_sum_ns),
        d.missed_slots,
        d.gaps,
        if d.lead_n > 0 { ms(d.lead_sum_ns) / d.lead_n as f64 } else { 0.0 },
        ms(d.lead_min_ns),
        d.waits,
        if d.waits > 0 { ms(d.wait_sum_ns) / d.waits as f64 } else { 0.0 },
        ms(d.wait_max_ns),
        d.wait_timeouts,
    );
}

/// The vsync the last present was for ([`claim_slot`]).
///
/// Releasing the compositor 3 ms before that vsync instead (SteamVR's running start) was
/// measured against releasing it at the vsync, in Beat Saber on an RTX 4060 Laptop GPU: no
/// fewer missed vsyncs (1-17 against 2-6 per 5 s), and the game got its poses no earlier.
static LAST_SLOT_NS: AtomicI64 = AtomicI64::new(0);

/// `PostPresent`, once pacing is on: blocks until the vsync the compositor's frame is for, so
/// its next frame starts on it like a real display's would, one frame per vsync. Never waits
/// more than two periods.
fn wait_for_vsync() {
    if !PACE_PRESENTS.load(Ordering::Acquire) {
        return;
    }
    let period = VSYNC_PERIOD_NS.load(Ordering::Acquire).clamp(1_000_000, 35_000_000);
    let start = Instant::now();
    let now = monotonic_ns();
    // The vsync `Present` claimed for this frame (`claim_slot`).
    let slot = LAST_SLOT_NS.load(Ordering::Acquire);
    let wait = (slot - now).clamp(0, 2 * period);
    let timed_out = wait == 2 * period;
    if wait > 0 {
        std::thread::sleep(Duration::from_nanos(wait as u64));
    }
    let waited = start.elapsed().as_nanos() as i64;
    let mut d = DIAG.lock().unwrap();
    d.waits += 1;
    d.wait_sum_ns += waited;
    d.wait_max_ns = d.wait_max_ns.max(waited);
    if timed_out {
        d.wait_timeouts += 1;
    }
}

/// `PostPresent` for a game at half rate (motion smoothing): blocks until the game is to start
/// its next frame, which SteamVR lets it do once this returns. That frame is for two vsyncs
/// after the one just presented: the game starts at that one if it needs both intervals, else
/// a vsync later, so that its picture is no older than it has to be.
fn hold_game() {
    let Some(overruns) = game_pace().1 else { return };
    let Some(slot) = with(|c| c.last_game.map(|g| g.slot_ns)) else { return };
    let period = VSYNC_PERIOD_NS.load(Ordering::Acquire);
    let start = if overruns { slot } else { slot + period };
    let wait = (start - monotonic_ns()).clamp(0, 3 * period.clamp(0, 35_000_000));
    std::thread::sleep(Duration::from_nanos(wait as u64));
}

/// When the last vsync event fired and the period, for stamping frames with the vsync they
/// were presented for.
static LAST_VSYNC_NS: AtomicI64 = AtomicI64::new(0);
static VSYNC_PERIOD_NS: AtomicI64 = AtomicI64::new(0);
/// Pending one-shot shift of the next vsync (nanoseconds, + = later), from the headset's phase
/// measurement.
pub static VSYNC_SHIFT_NS: AtomicI64 = AtomicI64::new(0);

/// The vsync a frame presented at `now_ns` is for: SteamVR's compositor starts at a vsync and
/// presents for the next one, which is also where SteamVR's `SecondsFromVsyncToPhotons` counts
/// from.
fn target_vsync_ns(now_ns: i64) -> i64 {
    let (last, period) = (LAST_VSYNC_NS.load(Ordering::Acquire), VSYNC_PERIOD_NS.load(Ordering::Acquire));
    if last == 0 || period <= 0 || now_ns < last {
        return now_ns;
    }
    last + ((now_ns - last) / period + 1) * period
}

/// The most one vsync interval is lengthened or shortened by the headset's phase corrections.
const MAX_SHIFT_PER_VSYNC_NS: i64 = 100_000;

/// Without a physical display SteamVR has no vsync, so the driver supplies it.
pub struct VsyncThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VsyncThread {
    pub fn start(refresh_hz: impl Fn() -> f32 + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("openlink-vsync".into())
                .spawn(move || {
                    let mut next = Instant::now();
                    // Phase correction from the headset not applied yet (+ = later).
                    let mut pending_shift: i64 = 0;
                    while !stop.load(Ordering::Acquire) {
                        let period = Duration::from_secs_f64(1.0 / refresh_hz().clamp(30.0, 240.0) as f64);
                        next += period;
                        // The headset's phase correction, spread over the following vsyncs at
                        // most `MAX_SHIFT_PER_VSYNC_NS` each. Applied at once (up to 2.7 ms
                        // every 5 s), a correction made one interval that much shorter, leaving
                        // the game's frame that much less time.
                        let shift = VSYNC_SHIFT_NS.swap(0, Ordering::AcqRel);
                        pending_shift += shift;
                        let step = pending_shift.clamp(-MAX_SHIFT_PER_VSYNC_NS, MAX_SHIFT_PER_VSYNC_NS);
                        pending_shift -= step;
                        if step > 0 {
                            next += Duration::from_nanos(step as u64);
                        } else if step < 0 {
                            next = next.checked_sub(Duration::from_nanos((-step) as u64)).unwrap_or(next);
                        }
                        let now = Instant::now();
                        if next > now {
                            std::thread::sleep(next - now);
                        } else {
                            next = now;
                        }
                        {
                            // How late the sleep woke (Windows timers can overshoot), and the
                            // headset's corrections, for `log_vsync_diag`.
                            let late = Instant::now().saturating_duration_since(next).as_nanos() as i64;
                            let mut d = DIAG.lock().unwrap();
                            d.ticks += 1;
                            if late > 1_000_000 {
                                d.late_ticks += 1;
                            }
                            d.late_max_ns = d.late_max_ns.max(late);
                            if shift != 0 {
                                d.shifts += 1;
                                d.shift_sum_ns += shift;
                            }
                        }
                        let vsync_ns = monotonic_ns();
                        LAST_VSYNC_NS.store(vsync_ns, Ordering::Release);
                        VSYNC_PERIOD_NS.store(period.as_nanos() as i64, Ordering::Release);
                        host().vsync_event(0.0);
                        *VSYNC_COUNT.lock().unwrap() += 1;
                        crate::guard((), || fill_vsync(vsync_ns, period.as_nanos() as i64));
                    }
                })
                .expect("spawn vsync thread")
        };
        Self { stop, thread: Some(thread) }
    }
}

impl Drop for VsyncThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
