//! H.265 encode with Vulkan Video (`VK_KHR_video_encode_h265`).
//!
//! Low-latency structure: one IDR, then P frames that each reference only the previous frame
//! (two DPB slots used alternately), no B frames, no reordering. Rate control is CBR when the
//! implementation offers it, with a VBV of about one and a half frames so a frame's size stays
//! close to the average.
//!
//! On AMD's Windows driver the encoder runs at a constant QP chosen per frame by
//! [`SoftRateControl`] instead: it accepts CBR and VBR but encodes at its default QP whatever
//! the bitrate (measured: identical streams at 20 and 200 Mbit/s). That and the other
//! per-driver differences are in [`Quirks`]. NVIDIA's does the same, without CBR, for bitrates
//! above the most its driver allows in CBR ([`Quirks::own_rate_above_max`]).
//!
//! The implementation writes the slice NAL units; VPS/SPS/PPS come from
//! `vkGetEncodedVideoSessionParametersKHR` and are prepended to every IDR.

use super::import::color_range;
use super::qp_map;
use super::vk::{check, Context, Result};
use ash::vk;
use ash::vk::native::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const NO_REFERENCE_PICTURE: u8 = 0xFF;
const BITSTREAM_SIZE: u64 = 16 << 20;
/// How the encoder drives this GPU's driver. Each behaviour was measured on the driver it is
/// for (AMD's Windows driver on an RX 6800, RADV, NVIDIA's Windows driver on an RTX 4060
/// Laptop GPU); other vendors get the plain spec behaviour.
#[derive(Clone, Copy, Debug)]
struct Quirks {
    /// Reset the session in the first frame's command buffer instead of a submission of its
    /// own. AMD's Windows driver needs this: after a reset submitted alone, every encode
    /// completes without encoding (its feedback query never becomes available). RADV and
    /// NVIDIA are happy either way, and keep the separate reset.
    reset_with_first_frame: bool,
    /// Rate control by choosing each frame's QP ourselves ([`SoftRateControl`]): AMD's Windows
    /// driver accepts CBR's bitrate but ignores it. The QP is passed as the CBR layer's minimum
    /// and maximum QP, which it does honour. (Its constant-QP mode would be the obvious way,
    /// but it encodes about three times slower there: 9.9 instead of 3.3 ms for 2176x1152.)
    /// NVIDIA's own CBR holds the bitrate.
    software_rate_control: bool,
    /// Choose each frame's QP ourselves too when the bitrate setting is above the most the
    /// driver's rate control takes, with that rate control off ([`Encoder::own_rate`]). NVIDIA's
    /// driver allows 120 Mbit/s (RTX 4080 SUPER, Windows, 610.88), so a tester who set 200 got 120
    /// without being told. Up to the driver's limit its CBR is used as ever. Not yet run on an
    /// NVIDIA GPU: if the first frame fails, CBR at the driver's limit is used instead.
    own_rate_above_max: bool,
    /// Enable SAO in the SPS. AMD's Windows driver writes SAO syntax into every slice header
    /// whatever the SPS says, so the SPS must say SAO is on or decoders misparse every slice
    /// after the SAO flags (FFmpeg: "alignment_bit_equal_to_one=0"; the Quest shows nothing).
    /// RADV and NVIDIA follow the SPS (NVIDIA: same PSNR and speed either way) and keep it off.
    sao: bool,
    /// `VkVideoEncodeQualityLevelInfoKHR` level; 0 is the default. AMD Windows (4 levels): 1 is
    /// as fast as 0 and better, +0.35 dB PSNR at the same bitrate (2144x1148 test pattern,
    /// 20 Mbit/s, 3.3 ms either way); 2 and 3 cost 25% more time for no gain over 1. NVIDIA
    /// (5 levels; 4128x2208, 120 Mbit/s, LOW_LATENCY): 0 to 2 encode identically in 5.7 ms,
    /// 3 and 4 take 12-14 ms for +0.04 dB.
    quality_level: u32,
    /// NVIDIA (4128x2208, quality level 0, CBR): ULTRA_LOW_LATENCY 11.1 ms, LOW_LATENCY 5.7 ms
    /// and 0.2 dB better at a slightly lower bitrate. Each encode still completes before the
    /// next is submitted (no lookahead, no reordering), so LOW_LATENCY adds no delay here.
    tuning: vk::VideoEncodeTuningModeKHR,
    /// log2 of the smallest coding block the SPS allows. NVIDIA searches every size the SPS
    /// allows, and 8x8 blocks over a 9-megapixel frame dominated its encode time: 26 instead of
    /// 5.7 ms for 4128x2208, for 0.02 dB PSNR. FFmpeg's `hevc_vulkan` uses 16 as well.
    min_cb_log2: u8,
    /// `VK_VIDEO_ENCODE_H265_RATE_CONTROL_REFERENCE_PATTERN_FLAT_BIT_KHR`: every P frame refers
    /// to the previous one, but the spec allows the hint only together with REGULAR_GOP, which
    /// on-demand IDRs break. RADV ignores the invalid combination and keeps it; other drivers
    /// are not given it.
    reference_pattern_flat: bool,
    /// Convert the next frame while the current one encodes, with two source images
    /// ([`Encoder::submit`] and [`Pending::finish`] on another thread), so a frame takes the
    /// longer of the two rather than their sum. AMD's Windows driver needs it at 90 Hz: a
    /// full-size Quest 3 frame (4160x2208) encodes in 10.3 ms, and with the 1-1.6 ms convert
    /// one after the other a 90 Hz stream managed 82 fps. NVIDIA under Linux keeps its clocks
    /// as low as the load allows (about 1 GHz on a laptop RTX 4060 streaming SteamVR's home),
    /// where a foveated Quest 3 frame took 2.7 ms to convert and 7.2 ms to encode: in sequence
    /// that fits 90 Hz but not 120. RADV pipelines too: on an RX 6800 a foveated Quest 3 frame
    /// takes about 7.8 ms to encode, and with a 40% foveation band (10.2 ms) encodes in
    /// sequence with the convert skipped frames at 90 Hz. The overlap costs no latency: a
    /// finisher thread sends each frame the moment its encode completes. Other vendors (Intel,
    /// untested) encode in sequence.
    pub pipelined: bool,
    /// The bitstream appears in our buffer, front to back, while the encoder is still at work,
    /// so it can be read and sent before the encode is complete ([`Pending::finish_in_parts`]).
    /// Vulkan promises nothing about the buffer before the fence, so this is only for drivers it
    /// was measured on, and what was read is compared with the finished bitstream every time.
    /// AMD's Windows driver (RX 6800, 3520x1888, 8.9 ms an encode): the first percent is there
    /// after 1.5 ms, half after 5-6 ms, the last byte 0.4 ms before the fence.
    written_in_order: bool,
}

impl Quirks {
    fn for_device(ctx: &Context) -> Self {
        let nvidia = ctx.vendor_id == super::vk::VENDOR_NVIDIA;
        let amd = ctx.vendor_id == super::vk::VENDOR_AMD;
        let amd_windows = cfg!(windows) && amd;
        Self {
            reset_with_first_frame: amd_windows,
            software_rate_control: amd_windows,
            own_rate_above_max: nvidia,
            sao: amd_windows,
            quality_level: if amd_windows { 1 } else { 0 },
            tuning: if nvidia {
                vk::VideoEncodeTuningModeKHR::LOW_LATENCY
            } else {
                vk::VideoEncodeTuningModeKHR::ULTRA_LOW_LATENCY
            },
            min_cb_log2: if nvidia { 4 } else { 3 },
            reference_pattern_flat: cfg!(target_os = "linux") && !nvidia,
            pipelined: cfg!(windows) || nvidia || amd,
            written_in_order: amd_windows,
        }
    }
}

impl Quirks {
    /// See [`Quirks::own_rate_above_max`].
    fn wants_own_rate(&self, highest_bps: u64, driver_max: u64) -> bool {
        self.own_rate_above_max && highest_bps > driver_max && !OWN_RATE_FAILED.load(Ordering::Acquire)
    }
}

/// The driver could not encode with its rate control off ([`Encoder::failed`]).
static OWN_RATE_FAILED: AtomicBool = AtomicBool::new(false);

/// An encode in flight, finished with [`Pending::finish`] or [`Pending::finish_in_parts`] (on any
/// thread).
pub struct Pending {
    device: ash::Device,
    fence: vk::Fence,
    query_pool: vk::QueryPool,
    bitstream: *const u8,
    /// What the feedback query said before the encode started ([`Self::complete_at`]).
    feedback_before: Option<Feedback>,
    /// VPS/SPS/PPS to put in front, for an IDR.
    headers: Option<Vec<u8>>,
    pub idr: bool,
    pub submitted: Instant,
}

// SAFETY: Vulkan handles and a pointer into persistently mapped memory. Only one thread uses
// them at a time: the encoder does not submit again (or get destroyed) before the pending
// encode is finished.
unsafe impl Send for Pending {}

pub struct FinishError {
    pub message: String,
    /// The GPU timed out or the device was lost.
    pub lost: bool,
    /// Bytes handed out by [`Pending::finish_in_parts`] are not the ones the encode ended with.
    pub torn: bool,
}

/// How long [`Pending::finish_in_parts`] sleeps between two looks at the bitstream. Windows
/// makes about half a millisecond of it.
const LOOK_INTERVAL: Duration = Duration::from_micros(250);
/// This close to when the encode should be complete it looks all the time instead, so the end of
/// the frame does not wait for a sleep to end.
const LOOK_CLOSELY: Duration = Duration::from_micros(600);
/// It gives up looking after this long and waits for the fence.
const LOOK_LIMIT: Duration = Duration::from_millis(50);
/// Bytes before the first unwritten one that are not trusted yet (a cache line).
const UNSETTLED: usize = 64;
/// Smallest part worth handing out: four datagrams.
const SMALLEST_PART: usize = 4 * openlink_protocol::video::PAYLOAD_LEN;

/// How far the encoder has got with the NAL unit it writes, front to back, into the `len` bytes
/// at `mem`, which were zero before: the offset of the first byte not written yet, or 0 if there
/// is nothing yet. Everything up to `from` is known to be written.
///
/// Three zero bytes in a row do not occur inside a NAL unit (an emulation prevention byte goes in
/// between), so where they do, nothing has been written, and the last byte of a NAL unit is
/// never zero.
///
/// # Safety
/// `mem` must be valid for reads of `len` bytes and aligned to 8. Others may write to it.
unsafe fn written(mem: *const u8, len: usize, from: usize) -> usize {
    const START_CODE: usize = 4;
    let (mut at, mut zeros) = (from.max(START_CODE), 0);
    while at < len {
        if at % 8 == 0 && at + 8 <= len {
            // SAFETY: in bounds and aligned; volatile, as the GPU writes here meanwhile.
            let word = unsafe { mem.add(at).cast::<u64>().read_volatile() };
            // None of the eight bytes is zero, as in most of a bitstream.
            if word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080 == 0 {
                (at, zeros) = (at + 8, 0);
                continue;
            }
        }
        // SAFETY: as above.
        zeros = if unsafe { mem.add(at).read_volatile() } == 0 { zeros + 1 } else { 0 };
        at += 1;
        if zeros == 3 {
            break;
        }
    }
    let end = at - zeros;
    if end <= START_CODE {
        0
    } else {
        end
    }
}

impl Pending {
    fn fail(message: String) -> FinishError {
        FinishError { message, lost: false, torn: false }
    }

    /// The feedback query's result, if there is one.
    fn feedback(&self) -> std::result::Result<Feedback, vk::Result> {
        // No WAIT: once the fence has signalled the feedback is written or never will be
        // (RADV busy-polls for it, and gives up only after its own long timeout).
        // One element = one query: ash passes the slice length as the query count.
        let mut result = [Feedback::default()];
        // SAFETY: our query pool, and a result of the layout it was created for.
        unsafe { self.device.get_query_pool_results(self.query_pool, 0, &mut result, vk::QueryResultFlags::WITH_STATUS_KHR) }?;
        Ok(result[0])
    }

    /// Waits for the encode (bounded). Returns where its bitstream starts in the buffer, and its
    /// length.
    fn wait(&self) -> std::result::Result<(usize, usize), FinishError> {
        if let Err(e) = super::vk::wait_bounded(&self.device, &[self.fence], "encode") {
            let lost = matches!(e, vk::Result::TIMEOUT | vk::Result::ERROR_DEVICE_LOST);
            return Err(FinishError { lost, ..Self::fail(format!("encode: {e:?}")) });
        }
        // SAFETY: our fence, which has signalled.
        unsafe { self.device.reset_fences(&[self.fence]) }.map_err(|e| Self::fail(format!("vkResetFences: {e:?}")))?;
        let Feedback { offset, size, status } =
            self.feedback().map_err(|e| Self::fail(format!("vkGetQueryPoolResults (encode feedback): {e:?}")))?;
        if status <= 0 {
            return Err(Self::fail(format!("encode failed with query status {status}")));
        }
        Ok((offset as usize, size as usize))
    }

    /// Bytes of the buffer the encoder is done with.
    ///
    /// # Safety
    /// The encoder must not write to them any more, so this is for after [`Self::wait`] (or for
    /// what [`written`] found, to be compared with what is there after it).
    unsafe fn bytes(&self, range: std::ops::Range<usize>) -> &[u8] {
        // SAFETY: inside the mapped buffer, which the encoder cannot write past.
        unsafe { std::slice::from_raw_parts(self.bitstream.add(range.start), range.len()) }
    }

    /// Waits for the encode (bounded) and returns its Annex B bitstream.
    pub fn finish(mut self) -> std::result::Result<Vec<u8>, FinishError> {
        let (offset, size) = self.wait()?;
        let mut out = self.headers.take().unwrap_or_default();
        // SAFETY: the encode is complete.
        out.extend_from_slice(unsafe { self.bytes(offset..offset + size) });
        Ok(out)
    }

    /// Whether the bitstream is complete at `end` bytes, before the fence says so: the driver
    /// reports the size as soon as it knows it. AMD's goes on reporting the previous encode's
    /// until then, although the query was reset, so only a new value counts; if two frames in a
    /// row have the same size, the fence decides.
    fn complete_at(&self, end: usize) -> bool {
        self.feedback().is_ok_and(|f| {
            f.status > 0 && f.offset == 0 && f.size as usize == end && self.feedback_before != Some(f)
        })
    }

    /// [`Self::finish`], but hands out the bitstream while the encoder is still writing it (only
    /// for [`Quirks::written_in_order`]): `part` gets it bit by bit, then `None` once it is
    /// complete. `expected` is about how long the encode takes.
    pub fn finish_in_parts(
        mut self,
        expected: Duration,
        mut part: impl FnMut(Option<&[u8]>),
    ) -> std::result::Result<Vec<u8>, FinishError> {
        let mut out = self.headers.take().unwrap_or_default();
        let headers = out.len();
        let (mut handed_out, mut complete) = (0, false);
        loop {
            let elapsed = self.submitted.elapsed();
            // SAFETY: our fence. An error is reported by the wait below.
            if elapsed > LOOK_LIMIT || unsafe { self.device.get_fence_status(self.fence) } != Ok(false) {
                break;
            }
            let have = out.len() - headers;
            // SAFETY: the mapped buffer, zeroed before the encode as far as it was used.
            let end = unsafe { written(self.bitstream, BITSTREAM_SIZE as usize, have) };
            complete = self.complete_at(end);
            let ready = if complete { end } else { end.saturating_sub(UNSETTLED) };
            if ready > have {
                // SAFETY: written already, and compared below with what is there at the end.
                out.extend_from_slice(unsafe { self.bytes(have..ready) });
            }
            if complete || out.len() - handed_out >= SMALLEST_PART {
                part(Some(&out[handed_out..]));
                handed_out = out.len();
            }
            if complete {
                part(None);
                break;
            }
            if elapsed + LOOK_CLOSELY < expected || elapsed > expected + LOOK_CLOSELY {
                std::thread::sleep(LOOK_INTERVAL);
            } else {
                std::hint::spin_loop();
            }
        }
        let (offset, size) = self.wait()?;
        let have = out.len() - headers;
        // SAFETY: the encode is complete.
        if offset != 0 || have > size || (complete && have < size) || out[headers..] != *unsafe { self.bytes(0..have) } {
            let message = format!("the encoder's output changed after {have} of {size} bytes (at {offset}) had been read");
            return Err(FinishError { torn: true, ..Self::fail(message) });
        }
        if !complete {
            // SAFETY: as above.
            out.extend_from_slice(unsafe { self.bytes(have..size) });
            part(Some(&out[handed_out..]));
            part(None);
        }
        Ok(out)
    }
}

/// Layer QP limits: both at `qp`, or none.
fn qp_limit_layer(qp: Option<i32>) -> vk::VideoEncodeH265RateControlLayerInfoKHR<'static> {
    let q = qp.unwrap_or(0);
    let qps = vk::VideoEncodeH265QpKHR { qp_i: q, qp_p: q, qp_b: q };
    vk::VideoEncodeH265RateControlLayerInfoKHR::default()
        .use_min_qp(qp.is_some())
        .min_qp(qps)
        .use_max_qp(qp.is_some())
        .max_qp(qps)
}

fn same_qp_limits(a: &vk::VideoEncodeH265RateControlLayerInfoKHR, b: &vk::VideoEncodeH265RateControlLayerInfoKHR) -> bool {
    a.use_min_qp == b.use_min_qp && a.use_max_qp == b.use_max_qp && a.min_qp.qp_p == b.min_qp.qp_p && a.max_qp.qp_p == b.max_qp.qp_p
}

/// Rate control from the outside: constant QP per frame, adjusted after each frame by how far
/// its size and a VBV-like budget are from the target.
struct SoftRateControl {
    /// Bytes per frame at the target bitrate.
    target: f64,
    /// Bytes the stream may run ahead of the target (the VBV).
    budget: f64,
    /// Bytes sent beyond the target so far, drained at the target rate (never negative).
    excess: f64,
    qp: f64,
    min_qp: f64,
    max_qp: f64,
    /// `Some`: also keeps single frames from growing far beyond the target
    /// ([`SoftRateControl::bounded`]).
    bounds: Option<Bounds>,
}

/// What [`SoftRateControl::bounded`] remembers.
#[derive(Clone, Copy, Default)]
struct Bounds {
    /// The QP the frame now being encoded was given.
    used: f64,
    /// QP and size of the last IDR.
    last_idr: Option<(f64, f64)>,
    /// The last frame was [`FAR_TOO_LARGE`].
    was_large: bool,
}

/// With [`Bounds`]: the most an IDR may take, in frames' worth of the bitrate, going by the last
/// one. IDRs of a game were 1.7 times a normal frame, so this only acts on the odd ones out.
const IDR_FRAMES: f64 = 2.0;
/// With [`Bounds`]: the least QP of an IDR. A dark, still menu brings the QP down to its minimum,
/// and an IDR at that QP is many times a normal frame.
const IDR_MIN_QP: f64 = 20.0;
/// With [`Bounds`]: the second frame in a row this many times the target is answered with the QP
/// that would have made it fit, instead of 4 QP a frame. Not the first: at a scene cut that is
/// one whole new picture and the next is small again, and answering it cost 2 dB for a dozen
/// frames.
const FAR_TOO_LARGE: f64 = 2.0;

/// QP added for IDRs: at the P frames' QP they were about 1.7 times as large, the likeliest
/// frames to overflow a buffer on the way to the headset, when one is sent to end a freeze.
/// The P frames after it bring the quality back.
const IDR_QP_OFFSET: i32 = 3;

impl SoftRateControl {
    fn new(bitrate_bps: u64, fps: f32, vbv_ms: u32, min_qp: i32, max_qp: i32) -> Self {
        let target = bitrate_bps as f64 / 8.0 / fps.max(1.0) as f64;
        Self {
            target,
            budget: (bitrate_bps as f64 / 8.0 * vbv_ms as f64 / 1000.0).max(target),
            excess: 0.0,
            // A typical starting point; the first frames correct it.
            qp: 28.0f64.clamp(min_qp as f64, max_qp as f64),
            // Low enough that the bitrate asked for is spent (at 18, a Quest 3 stream used a
            // quarter of 180 Mbit/s and looked softer than RADV's CBR at the same setting);
            // below this the bits buy nothing visible.
            min_qp: (min_qp as f64).max(10.0),
            max_qp: max_qp as f64,
            bounds: None,
        }
    }

    /// Also bounds single frames, for a driver whose CBR did so until now (NVIDIA's). AMD's never
    /// did, and streams well without. `headroom`: what the quantization delta map adds at most, so
    /// that no block's QP passes the maximum.
    fn bounded(mut self, headroom: f64) -> Self {
        self.bounds = Some(Bounds::default());
        self.max_qp -= headroom;
        self
    }

    /// [`Self::qp`], for the frame about to be encoded.
    fn pick(&mut self, idr: bool) -> i32 {
        let qp = self.qp(idr);
        if let Some(b) = &mut self.bounds {
            b.used = qp as f64;
        }
        qp
    }

    fn qp(&self, idr: bool) -> i32 {
        if let Some(b) = self.bounds.filter(|_| idr) {
            let fits = b.last_idr.map_or(0.0, |(qp, bytes)| qp + 6.0 * (bytes / (IDR_FRAMES * self.target)).log2());
            let qp = (self.qp.round() + IDR_QP_OFFSET as f64).max(fits.ceil()).max(IDR_MIN_QP);
            return qp.min(self.max_qp) as i32;
        }
        let offset = if idr { IDR_QP_OFFSET } else { 0 };
        (self.qp.round() as i32 + offset).min(self.max_qp as i32)
    }

    /// A new target bitrate (adaptive bitrate): the QP follows within a few frames.
    fn set_bitrate(&mut self, bitrate_bps: u64, fps: f32, vbv_ms: u32) {
        self.target = bitrate_bps as f64 / 8.0 / fps.max(1.0) as f64;
        self.budget = (bitrate_bps as f64 / 8.0 * vbv_ms as f64 / 1000.0).max(self.target);
        self.excess = self.excess.min(self.budget);
    }

    /// A frame of `bytes` was encoded at [`Self::qp`]; choose the next QP. Every 6 QP halves
    /// the size, so the frame's distance from the target is `6 * log2(bytes / target)` QP.
    /// Half of that is applied (scene changes would otherwise make it oscillate), plus a push
    /// from the excess so the average holds. IDRs are excluded from the size term: they are
    /// meant to be large, and only their excess has to be paid back.
    fn update(&mut self, bytes: usize, idr: bool) {
        let bytes = bytes.max(1) as f64;
        self.excess = (self.excess + bytes - self.target).max(0.0);
        let size_term = if idr { 0.0 } else { 0.5 * 6.0 * (bytes / self.target).log2() };
        let excess_term = 3.0 * (self.excess / self.budget).min(2.0);
        // Down slowly (a frame smaller than the target is often just a still moment), up fast.
        let mut step = (size_term + excess_term).clamp(-1.0, 4.0);
        if let Some(b) = &mut self.bounds {
            let large = bytes > FAR_TOO_LARGE * self.target;
            if idr {
                b.last_idr = Some((b.used, bytes));
            } else if large && b.was_large {
                step = step.max(b.used + 6.0 * (bytes / self.target).log2() - self.qp);
            }
            b.was_large = large;
        }
        self.qp = (self.qp + step).clamp(self.min_qp, self.max_qp);
    }
}
/// `log2_max_pic_order_cnt_lsb_minus4` at its maximum: POC LSBs wrap every 65536 frames.
/// (At 4, POC passed its 8-bit LSB range after 256 frames and the encode hung the GPU.)
const LOG2_MAX_POC_LSB_MINUS4: u8 = 12;
/// Frames between forced IDRs, keeping POC below the LSB range so it never wraps
/// (about 6 minutes at 90 fps).
const MAX_GOP: u32 = 1 << 15;

pub struct EncoderConfig<'a> {
    /// Picture size (what the decoder shows), before alignment.
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub bitrate_bps: u64,
    /// The highest bitrate [`Encoder::set_bitrate`] will be given (the bitrate setting, where
    /// adaptive bitrate starts lower).
    pub highest_bps: u64,
    /// QP offset for the block whose center is at the given pixel (coded frame, may lie in the
    /// padding past `width` x `height`): positive is lower quality. Applied with a quantization
    /// delta map where the implementation has one, ignored otherwise. Rate control still holds
    /// the bitrate, so raising QP somewhere lowers it elsewhere.
    pub qp_offset: Option<&'a dyn Fn(u32, u32) -> f32>,
}

/// What the implementation offers for H.265 quantization delta maps.
#[derive(Clone, Copy)]
struct QpCaps {
    max_extent: vk::Extent2D,
    min_delta: i32,
    max_delta: i32,
}

/// The delta map in use: an image of one QP offset per `texel` pixels, constant for the
/// encoder's life.
struct QpMap {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    extent: vk::Extent2D,
}

/// Size constraints the converter must honour.
pub struct Layout {
    /// Coded size: the picture size rounded up to the encoder's granularity.
    pub coded_width: u32,
    pub coded_height: u32,
}

struct Profile {
    h265: vk::VideoEncodeH265ProfileInfoKHR<'static>,
    usage: vk::VideoEncodeUsageInfoKHR<'static>,
    info: vk::VideoProfileInfoKHR<'static>,
}

impl Profile {
    /// Boxed so the `p_next` chain stays valid when moved.
    fn new(tuning: vk::VideoEncodeTuningModeKHR) -> Box<Self> {
        let mut p = Box::new(Self {
            h265: vk::VideoEncodeH265ProfileInfoKHR::default()
                .std_profile_idc(StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN),
            usage: vk::VideoEncodeUsageInfoKHR::default()
                .video_usage_hints(vk::VideoEncodeUsageFlagsKHR::STREAMING)
                .video_content_hints(vk::VideoEncodeContentFlagsKHR::RENDERED)
                .tuning_mode(tuning),
            info: vk::VideoProfileInfoKHR::default()
                .video_codec_operation(vk::VideoCodecOperationFlagsKHR::ENCODE_H265)
                .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
                .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
                .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8),
        });
        p.usage.p_next = (&raw const p.h265).cast();
        p.info.p_next = (&raw const p.usage).cast();
        p
    }

    fn list(&self) -> vk::VideoProfileListInfoKHR<'_> {
        vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(&self.info))
    }
}

struct Caps {
    video: vk::VideoCapabilitiesKHR<'static>,
    encode: vk::VideoEncodeCapabilitiesKHR<'static>,
    h265: vk::VideoEncodeH265CapabilitiesKHR<'static>,
    qp_map: Option<QpCaps>,
}

fn query_caps(ctx: &Context, profile: &Profile) -> Result<Caps> {
    let mut h265q = qp_map::H265Capabilities {
        s_type: qp_map::ST_H265_CAPABILITIES,
        p_next: std::ptr::null_mut(),
        min_qp_delta: 0,
        max_qp_delta: 0,
    };
    let mut qcaps = qp_map::Capabilities {
        s_type: qp_map::ST_CAPABILITIES,
        p_next: (&raw mut h265q).cast(),
        max_extent: vk::Extent2D::default(),
    };
    let mut h265 = vk::VideoEncodeH265CapabilitiesKHR::default();
    let mut encode = vk::VideoEncodeCapabilitiesKHR::default();
    let mut video = vk::VideoCapabilitiesKHR::default();
    if ctx.quantization_map {
        h265.p_next = (&raw mut qcaps).cast();
    }
    encode.p_next = (&raw mut h265).cast();
    video.p_next = (&raw mut encode).cast();
    // SAFETY: valid physical device, profile and output chain (the quantization map structs
    // only when the extension is enabled).
    let r = unsafe {
        (ctx.video_queue_instance.get_physical_device_video_capabilities_khr)(ctx.pdev, &profile.info, &mut video)
    };
    check(r.result(), "vkGetPhysicalDeviceVideoCapabilitiesKHR")?;
    video.p_next = std::ptr::null_mut();
    encode.p_next = std::ptr::null_mut();
    h265.p_next = std::ptr::null_mut();
    let qp_map = (ctx.quantization_map && encode.flags.contains(qp_map::CAPABILITY_DELTA_MAP)).then_some(QpCaps {
        max_extent: qcaps.max_extent,
        min_delta: h265q.min_qp_delta,
        max_delta: h265q.max_qp_delta,
    });
    Ok(Caps { video, encode, h265, qp_map })
}

/// A delta map format for `ctb`-sized coding tree blocks that can be written from the host
/// (linear tiling): format and texel size. The smallest texel size wins (finer steps).
fn qp_map_format(
    ctx: &Context,
    profile: &Profile,
    ctb: vk::VideoEncodeH265CtbSizeFlagsKHR,
) -> Result<Option<(vk::Format, vk::Extent2D)>> {
    let mut list = profile.list();
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default().image_usage(qp_map::USAGE_DELTA_MAP).push_next(&mut list);
    let f = &ctx.video_queue_instance.get_physical_device_video_format_properties_khr;
    let mut n = 0u32;
    // SAFETY: Vulkan two-call enumeration; each output element carries its own chain of the
    // extension's property structs, which live (boxed, unmoved) until the call returns.
    unsafe {
        check(f(ctx.pdev, &info, &mut n, std::ptr::null_mut()).result(), "vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
        let mut h265: Vec<_> = (0..n)
            .map(|_| qp_map::H265FormatProperties {
                s_type: qp_map::ST_H265_FORMAT_PROPERTIES,
                p_next: std::ptr::null_mut(),
                compatible_ctb_sizes: vk::VideoEncodeH265CtbSizeFlagsKHR::empty(),
            })
            .collect();
        let mut texel: Vec<_> = h265
            .iter_mut()
            .map(|h| qp_map::FormatProperties {
                s_type: qp_map::ST_FORMAT_PROPERTIES,
                p_next: (h as *mut qp_map::H265FormatProperties).cast(),
                texel_size: vk::Extent2D::default(),
            })
            .collect();
        let mut props: Vec<_> = texel
            .iter_mut()
            .map(|t| vk::VideoFormatPropertiesKHR { p_next: (t as *mut qp_map::FormatProperties).cast(), ..Default::default() })
            .collect();
        check(f(ctx.pdev, &info, &mut n, props.as_mut_ptr()).result(), "vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
        let found: Vec<_> = (0..n as usize)
            .map(|i| (props[i].format, texel[i].texel_size, props[i].image_tiling, props[i].image_usage_flags, h265[i].compatible_ctb_sizes))
            .collect();
        log::info!("H.265 quantization delta map formats (format, texel, tiling, usage, CTBs): {found:?}");
        Ok(found
            .into_iter()
            .filter(|&(format, t, tiling, usage, ctbs)| {
                tiling == vk::ImageTiling::LINEAR &&
                ctbs.contains(ctb)
                    && t.width == t.height
                    && t.width.is_power_of_two()
                    && usage.contains(qp_map::USAGE_DELTA_MAP)
                    && matches!(format, vk::Format::R8_SINT | vk::Format::R16_SINT | vk::Format::R32_SINT)
            })
            .min_by_key(|&(_, t, ..)| t.width)
            .map(|(format, t, ..)| (format, t)))
    }
}

/// Largest picture the H.265 encoder takes.
pub fn max_extent(ctx: &Context) -> Result<vk::Extent2D> {
    Ok(query_caps(ctx, &Profile::new(Quirks::for_device(ctx).tuning))?.video.max_coded_extent)
}

/// One encode feedback query result: the flags the pool was created with, then the status.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Feedback {
    offset: u32,
    size: u32,
    status: i32,
}

fn align(v: u32, a: u32) -> u32 {
    v.div_ceil(a.max(1)) * a.max(1)
}

pub struct Encoder {
    profile: Box<Profile>,
    session: vk::VideoSessionKHR,
    session_memory: Vec<vk::DeviceMemory>,
    params: vk::VideoSessionParametersKHR,
    /// VPS + SPS + PPS, prepended to IDR frames.
    headers: Vec<u8>,
    /// NV12 source picture, written by the compute queue, read by the encode queue.
    /// The image the next frame is converted into.
    pub src: vk::Image,
    src_memory: vk::DeviceMemory,
    src_view: vk::ImageView,
    /// With [`Quirks::pipelined`]: a second source image, swapped with `src` at each submit.
    spare_src: Option<(vk::Image, vk::DeviceMemory, vk::ImageView)>,
    dpb: vk::Image,
    dpb_memory: vk::DeviceMemory,
    dpb_views: [vk::ImageView; 2],
    bitstream: vk::Buffer,
    bitstream_memory: vk::DeviceMemory,
    bitstream_ptr: *mut u8,
    /// Bytes at the start of the bitstream buffer that may not be zero.
    bitstream_used: usize,
    query_pool: vk::QueryPool,
    qp_map: Option<QpMap>,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    rc_mode: vk::VideoEncodeRateControlModeFlagsKHR,
    rc_layer: vk::VideoEncodeRateControlLayerInfoKHR<'static>,
    /// A bitrate asked for with [`Encoder::set_bitrate`], applied with the next frame.
    next_bitrate: Option<u64>,
    /// The highest bitrate in this mode, and the frame rate (for [`SoftRateControl`]).
    max_bitrate: u64,
    /// The highest bitrate of the implementation's own rate control.
    driver_max_bitrate: u64,
    /// The QP is chosen here because the bitrate may go above `driver_max_bitrate`
    /// ([`Quirks::own_rate_above_max`]).
    own_rate: bool,
    /// The implementation can encode with its rate control off.
    can_own_rate: bool,
    /// Whether a frame has been submitted, and one has come out.
    started: bool,
    proven: bool,
    fps: f32,
    /// The QP limits in effect (none unless [`SoftRateControl`] sets them), chained to
    /// `rc_layer`.
    rc_layer_h265: vk::VideoEncodeH265RateControlLayerInfoKHR<'static>,
    rc_h265: vk::VideoEncodeH265RateControlInfoKHR<'static>,
    vbv_ms: u32,
    constant_qp: i32,
    /// `VkVideoEncodeQualityLevelInfoKHR` level ([`Quirks::quality_level`]); 0 is the default.
    quality_level: u32,
    /// The QP of each frame, chosen here (see [`Quirks::software_rate_control`]).
    soft_rc: Option<SoftRateControl>,
    pub layout: Layout,
    /// Frames since the last IDR.
    frame_in_gop: u32,
    idr_requested: bool,
    dpb_initialised: bool,
    quirks: Quirks,
}

// SAFETY: the mapped pointer is only used by the owning thread.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(ctx: &Context, cfg: &EncoderConfig) -> Result<Self> {
        let quirks = Quirks::for_device(ctx);
        log::debug!("H.265 encoder: {quirks:?}");
        let profile = Profile::new(quirks.tuning);
        let caps = query_caps(ctx, &profile)?;
        let granularity = caps.video.picture_access_granularity;
        let coded_width = align(align(cfg.width, 8), granularity.width.max(caps.encode.encode_input_picture_granularity.width));
        let coded_height = align(align(cfg.height, 8), granularity.height.max(caps.encode.encode_input_picture_granularity.height));
        log::info!(
            "H.265 encode caps: coded {}x{}..{}x{}, granularity {}x{}, {} DPB slots, rate control {:?}, max level {}, ctb {:?}, qp {}..{}, {} quality levels",
            caps.video.min_coded_extent.width,
            caps.video.min_coded_extent.height,
            caps.video.max_coded_extent.width,
            caps.video.max_coded_extent.height,
            granularity.width,
            granularity.height,
            caps.video.max_dpb_slots,
            caps.encode.rate_control_modes,
            caps.h265.max_level_idc,
            caps.h265.ctb_sizes,
            caps.h265.min_qp,
            caps.h265.max_qp,
            caps.encode.max_quality_levels,
        );
        if coded_width > caps.video.max_coded_extent.width || coded_height > caps.video.max_coded_extent.height {
            return Err(format!(
                "{coded_width}x{coded_height} exceeds the encoder's maximum {}x{}",
                caps.video.max_coded_extent.width, caps.video.max_coded_extent.height
            ));
        }
        if caps.video.max_dpb_slots < 2 || caps.video.max_active_reference_pictures < 1 {
            return Err("encoder lacks the 2 DPB slots / 1 reference we need".into());
        }
        let extent = vk::Extent2D { width: coded_width, height: coded_height };
        let format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
        check_format(ctx, &profile, vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR, format)?;
        check_format(ctx, &profile, vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR, format)?;

        let d = &ctx.device;
        let vq = &ctx.video_queue;

        let ctb_log2 = if caps.h265.ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_64) {
            6
        } else if caps.h265.ctb_sizes.contains(vk::VideoEncodeH265CtbSizeFlagsKHR::TYPE_32) {
            5
        } else {
            4
        };
        let ctb_flag = vk::VideoEncodeH265CtbSizeFlagsKHR::from_raw(1 << (ctb_log2 - 4));

        // Quantization delta map, if asked for and offered.
        let qp_plan = match (cfg.qp_offset, caps.qp_map) {
            (None, _) => None,
            (Some(_), None) => {
                log::info!("H.265 encoder: no quantization delta maps here; encoding at uniform quality");
                None
            }
            (Some(offset), Some(qcaps)) => match qp_map_format(ctx, &profile, ctb_flag)? {
                None => {
                    log::info!("H.265 encoder: no usable quantization delta map format; encoding at uniform quality");
                    None
                }
                Some((format, texel)) => {
                    let extent = vk::Extent2D {
                        width: coded_width.div_ceil(texel.width),
                        height: coded_height.div_ceil(texel.height),
                    };
                    if extent.width > qcaps.max_extent.width || extent.height > qcaps.max_extent.height {
                        log::info!("H.265 encoder: delta map {extent:?} over the maximum {:?}; uniform quality", qcaps.max_extent);
                        None
                    } else {
                        let deltas: Vec<i32> = (0..extent.height)
                            .flat_map(|y| (0..extent.width).map(move |x| (x, y)))
                            .map(|(x, y)| {
                                let center = |i: u32, t: u32| i * t + t / 2;
                                let v = offset(center(x, texel.width), center(y, texel.height)).round();
                                (v as i32).clamp(qcaps.min_delta, qcaps.max_delta)
                            })
                            .collect();
                        log::info!(
                            "H.265 encoder: quantization delta map {}x{} of {}x{} px ({format:?}), QP offsets {}..{} (allowed {}..{})",
                            extent.width,
                            extent.height,
                            texel.width,
                            texel.height,
                            deltas.iter().min().unwrap_or(&0),
                            deltas.iter().max().unwrap_or(&0),
                            qcaps.min_delta,
                            qcaps.max_delta,
                        );
                        Some((format, texel, extent, deltas))
                    }
                }
            },
        };

        // Session.
        let session_info = vk::VideoSessionCreateInfoKHR::default()
            .queue_family_index(ctx.encode_family)
            .video_profile(&profile.info)
            .picture_format(format)
            .max_coded_extent(extent)
            .reference_picture_format(format)
            .max_dpb_slots(2)
            .max_active_reference_pictures(1)
            .std_header_version(&caps.video.std_header_version)
            .flags(if qp_plan.is_some() { qp_map::SESSION_ALLOW_DELTA_MAP } else { vk::VideoSessionCreateFlagsKHR::empty() });
        let mut session = vk::VideoSessionKHR::null();
        // SAFETY: valid create info.
        check(
            unsafe { (vq.create_video_session_khr)(d.handle(), &session_info, std::ptr::null(), &mut session) }.result(),
            "vkCreateVideoSessionKHR",
        )?;
        // Everything created from here on is destroyed again if a later step fails.
        let mut undo = super::vk::Undo::new(ctx);
        // SAFETY (every `undo` step): objects just created, never submitted.
        undo.push(move |c| unsafe { (c.video_queue.destroy_video_session_khr)(c.device.handle(), session, std::ptr::null()) });
        let session_memory = bind_session_memory(ctx, session)?;
        {
            let memory = session_memory.clone();
            undo.push(move |c| memory.into_iter().for_each(|m| unsafe { c.device.free_memory(m, None) }));
        }

        // Parameter sets.
        let tb_max_log2 = if caps.h265.transform_block_sizes.contains(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_32) {
            5
        } else if caps.h265.transform_block_sizes.contains(vk::VideoEncodeH265TransformBlockSizeFlagsKHR::TYPE_16) {
            4
        } else {
            3
        };
        let mut ptl = StdVideoH265ProfileTierLevel {
            flags: unsafe { std::mem::zeroed() },
            general_profile_idc: StdVideoH265ProfileIdc_STD_VIDEO_H265_PROFILE_IDC_MAIN,
            general_level_idc: caps.h265.max_level_idc,
        };
        ptl.flags.set_general_progressive_source_flag(1);
        ptl.flags.set_general_frame_only_constraint_flag(1);
        let mut dpbm: StdVideoH265DecPicBufMgr = unsafe { std::mem::zeroed() };
        dpbm.max_dec_pic_buffering_minus1[0] = 1;
        dpbm.max_num_reorder_pics[0] = 0;

        let mut vps: StdVideoH265VideoParameterSet = unsafe { std::mem::zeroed() };
        vps.flags.set_vps_temporal_id_nesting_flag(1);
        vps.flags.set_vps_sub_layer_ordering_info_present_flag(1);
        vps.pDecPicBufMgr = &dpbm;
        vps.pProfileTierLevel = &ptl;

        let mut vui: StdVideoH265SequenceParameterSetVui = unsafe { std::mem::zeroed() };
        vui.flags.set_video_signal_type_present_flag(1);
        vui.flags.set_video_full_range_flag(0);
        vui.flags.set_colour_description_present_flag(1);
        vui.video_format = 5; // unspecified
        vui.colour_primaries = 1; // BT.709
        vui.transfer_characteristics = 1;
        vui.matrix_coeffs = 1;

        let mut sps: StdVideoH265SequenceParameterSet = unsafe { std::mem::zeroed() };
        sps.flags.set_sps_temporal_id_nesting_flag(1);
        sps.flags.set_sps_sub_layer_ordering_info_present_flag(1);
        sps.flags.set_vui_parameters_present_flag(1);
        if quirks.sao {
            sps.flags.set_sample_adaptive_offset_enabled_flag(1);
        }
        sps.chroma_format_idc = StdVideoH265ChromaFormatIdc_STD_VIDEO_H265_CHROMA_FORMAT_IDC_420;
        sps.pic_width_in_luma_samples = coded_width;
        sps.pic_height_in_luma_samples = coded_height;
        sps.log2_max_pic_order_cnt_lsb_minus4 = LOG2_MAX_POC_LSB_MINUS4;
        let min_cb_log2 = quirks.min_cb_log2.min(ctb_log2);
        sps.log2_min_luma_coding_block_size_minus3 = min_cb_log2 - 3;
        sps.log2_diff_max_min_luma_coding_block_size = ctb_log2 - min_cb_log2;
        sps.log2_min_luma_transform_block_size_minus2 = 0;
        sps.log2_diff_max_min_luma_transform_block_size = tb_max_log2 - 2;
        sps.max_transform_hierarchy_depth_inter = (ctb_log2 - 2).min(3);
        sps.max_transform_hierarchy_depth_intra = (ctb_log2 - 2).min(3);
        if coded_width != cfg.width || coded_height != cfg.height {
            // Offsets are in chroma samples (SubWidthC = SubHeightC = 2 for 4:2:0).
            sps.flags.set_conformance_window_flag(1);
            sps.conf_win_right_offset = (coded_width - cfg.width) / 2;
            sps.conf_win_bottom_offset = (coded_height - cfg.height) / 2;
        }
        sps.pProfileTierLevel = &ptl;
        sps.pDecPicBufMgr = &dpbm;
        sps.pSequenceParameterSetVui = &vui;

        let mut pps: StdVideoH265PictureParameterSet = unsafe { std::mem::zeroed() };
        pps.flags.set_cu_qp_delta_enabled_flag(1);
        if let Some((_, texel, ..)) = &qp_plan {
            // QP may change every texel of the delta map, which can be smaller than a CTB, but
            // not below the smallest coding block (the PPS may not ask for more depth).
            pps.diff_cu_qp_delta_depth = ctb_log2.saturating_sub(texel.width.ilog2() as u8).min(ctb_log2 - min_cb_log2);
        }
        pps.flags.set_pps_loop_filter_across_slices_enabled_flag(1);
        pps.num_ref_idx_l0_default_active_minus1 = 0;

        let (vpss, spss, ppss) = ([vps], [sps], [pps]);
        let add = vk::VideoEncodeH265SessionParametersAddInfoKHR::default()
            .std_vp_ss(&vpss)
            .std_sp_ss(&spss)
            .std_pp_ss(&ppss);
        let qp_params = qp_map::SessionParameters {
            s_type: qp_map::ST_SESSION_PARAMETERS,
            p_next: std::ptr::null(),
            texel_size: qp_plan.as_ref().map_or_else(vk::Extent2D::default, |(_, t, ..)| *t),
        };
        let mut h265_params = vk::VideoEncodeH265SessionParametersCreateInfoKHR::default()
            .max_std_vps_count(1)
            .max_std_sps_count(1)
            .max_std_pps_count(1)
            .parameters_add_info(&add);
        if qp_plan.is_some() {
            h265_params.p_next = (&raw const qp_params).cast();
        }
        let quality_level = quirks.quality_level.min(caps.encode.max_quality_levels.saturating_sub(1));
        let mut quality_info = vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(quality_level);
        let params_info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(session)
            .flags(if qp_plan.is_some() {
                qp_map::PARAMETERS_MAP_COMPATIBLE
            } else {
                vk::VideoSessionParametersCreateFlagsKHR::empty()
            })
            .push_next(&mut h265_params);
        // Parameters must be made for the quality level the session runs at.
        let params_info = if quality_level != 0 { params_info.push_next(&mut quality_info) } else { params_info };
        let mut params = vk::VideoSessionParametersKHR::null();
        // SAFETY: valid create info; the std structs outlive the call.
        check(
            unsafe { (vq.create_video_session_parameters_khr)(d.handle(), &params_info, std::ptr::null(), &mut params) }
                .result(),
            "vkCreateVideoSessionParametersKHR",
        )?;
        undo.push(move |c| unsafe {
            (c.video_queue.destroy_video_session_parameters_khr)(c.device.handle(), params, std::ptr::null())
        });
        let headers = encoded_headers(ctx, params)?;

        // Images and buffers.
        let families = [ctx.compute_family, ctx.encode_family];
        let mut src_list = profile.list();
        let src_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: coded_width, height: coded_height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::VIDEO_ENCODE_SRC_KHR | vk::ImageUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::CONCURRENT)
            .queue_family_indices(&families)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut src_list);
        let mut dpb_list = profile.list();
        let dpb_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: coded_width, height: coded_height, depth: 1 })
            .mip_levels(1)
            .array_layers(2)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::VIDEO_ENCODE_DPB_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut dpb_list);
        let view = |image, layer| {
            let info = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(vk::ImageSubresourceRange { base_array_layer: layer, ..color_range() });
            // SAFETY: valid create info.
            check(unsafe { d.create_image_view(&info, None) }, "vkCreateImageView (video)")
        };
        let mut bs_list = profile.list();
        let bs_info = vk::BufferCreateInfo::default()
            .size(BITSTREAM_SIZE)
            .usage(vk::BufferUsageFlags::VIDEO_ENCODE_DST_KHR)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .push_next(&mut bs_list);
        let mut feedback = vk::QueryPoolVideoEncodeFeedbackCreateInfoKHR::default().encode_feedback_flags(
            vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BUFFER_OFFSET | vk::VideoEncodeFeedbackFlagsKHR::BITSTREAM_BYTES_WRITTEN,
        );
        let mut qp_profile = profile.info;
        qp_profile.p_next = profile.info.p_next;
        feedback.p_next = (&raw const qp_profile).cast();
        let mut qp_info = vk::QueryPoolCreateInfo::default()
            .query_type(vk::QueryType::VIDEO_ENCODE_FEEDBACK_KHR)
            .query_count(1);
        qp_info.p_next = (&raw const feedback).cast();

        // SAFETY: valid create infos throughout.
        let (src, src_memory, src_view, dpb, dpb_memory, dpb_views, bitstream, bitstream_memory, bitstream_ptr, query_pool) = unsafe {
            let src = check(d.create_image(&src_info, None), "vkCreateImage (encode src)")?;
            undo.push(move |c| c.device.destroy_image(src, None));
            let src_memory = ctx.bind_image_memory(src, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            undo.push(move |c| c.device.free_memory(src_memory, None));
            let src_view = view(src, 0)?;
            undo.push(move |c| c.device.destroy_image_view(src_view, None));
            let dpb = check(d.create_image(&dpb_info, None), "vkCreateImage (DPB)")?;
            undo.push(move |c| c.device.destroy_image(dpb, None));
            let dpb_memory = ctx.bind_image_memory(dpb, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            undo.push(move |c| c.device.free_memory(dpb_memory, None));
            let dpb_view0 = view(dpb, 0)?;
            undo.push(move |c| c.device.destroy_image_view(dpb_view0, None));
            let dpb_view1 = view(dpb, 1)?;
            undo.push(move |c| c.device.destroy_image_view(dpb_view1, None));
            let dpb_views = [dpb_view0, dpb_view1];
            let bitstream = check(d.create_buffer(&bs_info, None), "vkCreateBuffer (bitstream)")?;
            undo.push(move |c| c.device.destroy_buffer(bitstream, None));
            let bitstream_memory = ctx
                .bind_buffer_memory(
                    bitstream,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT | vk::MemoryPropertyFlags::HOST_CACHED,
                )
                .or_else(|_| {
                    ctx.bind_buffer_memory(bitstream, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
                })?;
            // Freeing mapped memory unmaps it.
            undo.push(move |c| c.device.free_memory(bitstream_memory, None));
            let bitstream_ptr = check(
                d.map_memory(bitstream_memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()),
                "vkMapMemory",
            )? as *mut u8;
            let query_pool = check(d.create_query_pool(&qp_info, None), "vkCreateQueryPool")?;
            undo.push(move |c| c.device.destroy_query_pool(query_pool, None));
            (src, src_memory, src_view, dpb, dpb_memory, dpb_views, bitstream, bitstream_memory, bitstream_ptr, query_pool)
        };
        let spare_src = if quirks.pipelined {
            // SAFETY: as above.
            unsafe {
                let image = check(d.create_image(&src_info, None), "vkCreateImage (encode src)")?;
                undo.push(move |c| c.device.destroy_image(image, None));
                let memory = ctx.bind_image_memory(image, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
                undo.push(move |c| c.device.free_memory(memory, None));
                let image_view = view(image, 0)?;
                undo.push(move |c| c.device.destroy_image_view(image_view, None));
                Some((image, memory, image_view))
            }
        } else {
            None
        };

        let qp_map = match qp_plan {
            Some((format, _, extent, deltas)) => {
                let m = create_qp_map(ctx, &profile, format, extent, &deltas)?;
                let (image, memory, image_view) = (m.image, m.memory, m.view);
                undo.push(move |c| unsafe {
                    c.device.destroy_image_view(image_view, None);
                    c.device.destroy_image(image, None);
                    c.device.free_memory(memory, None);
                });
                Some(m)
            }
            None => None,
        };

        let pool = ctx.command_pool(ctx.encode_family)?;
        undo.push(move |c| unsafe { c.device.destroy_command_pool(pool, None) });
        let cmd = ctx.command_buffer(pool)?;
        let fence = ctx.fence()?;
        undo.disarm();

        let modes = caps.encode.rate_control_modes;
        let rc_mode = [
            vk::VideoEncodeRateControlModeFlagsKHR::CBR,
            vk::VideoEncodeRateControlModeFlagsKHR::VBR,
            vk::VideoEncodeRateControlModeFlagsKHR::DISABLED,
        ]
        .into_iter()
        .find(|m| modes.contains(*m))
        .unwrap_or(vk::VideoEncodeRateControlModeFlagsKHR::DEFAULT);
        let driver_max_bitrate = caps.encode.max_bitrate.max(1);
        let can_own_rate = modes.contains(vk::VideoEncodeRateControlModeFlagsKHR::DISABLED);
        let own_rate = can_own_rate && quirks.wants_own_rate(cfg.highest_bps, driver_max_bitrate);
        let rc_mode = if own_rate { vk::VideoEncodeRateControlModeFlagsKHR::DISABLED } else { rc_mode };
        let max_bitrate = if own_rate { u64::MAX } else { driver_max_bitrate };
        if cfg.highest_bps > max_bitrate {
            log::warn!(
                "H.265 encoder: {:.0} Mbit/s asked for, but the GPU's driver allows {:.0}",
                cfg.highest_bps as f64 / 1e6,
                max_bitrate as f64 / 1e6
            );
        }
        let bitrate = cfg.bitrate_bps.min(max_bitrate);
        let fps_milli = (cfg.fps * 1000.0).round() as u32;
        let rc_layer = vk::VideoEncodeRateControlLayerInfoKHR::default()
            .average_bitrate(bitrate)
            .max_bitrate(bitrate)
            .frame_rate_numerator(fps_milli)
            .frame_rate_denominator(1000);
        let rc_flags = if quirks.reference_pattern_flat {
            vk::VideoEncodeH265RateControlFlagsKHR::REFERENCE_PATTERN_FLAT
        } else {
            vk::VideoEncodeH265RateControlFlagsKHR::empty()
        };
        let rc_h265 = vk::VideoEncodeH265RateControlInfoKHR::default()
            .flags(rc_flags)
            .gop_frame_count(0)
            .idr_period(0)
            .consecutive_b_frame_count(0)
            .sub_layer_count(1);
        let vbv_ms = ((1500.0 / cfg.fps).ceil() as u32).max(1);
        log::info!(
            "H.265 encoder: {}x{} (coded {coded_width}x{coded_height}) @ {} fps, {:.0} Mbit/s, rate control {}, VBV {vbv_ms} ms",
            cfg.width,
            cfg.height,
            cfg.fps,
            bitrate as f64 / 1e6,
            if quirks.software_rate_control || own_rate {
                format!("{rc_mode:?} with the QP set per frame")
            } else {
                format!("{rc_mode:?}")
            }
        );

        let mut enc = Self {
            profile,
            session,
            session_memory,
            params,
            headers,
            src,
            src_memory,
            src_view,
            spare_src,
            dpb,
            dpb_memory,
            dpb_views,
            bitstream,
            bitstream_memory,
            bitstream_ptr,
            bitstream_used: BITSTREAM_SIZE as usize,
            query_pool,
            qp_map,
            pool,
            cmd,
            fence,
            rc_mode,
            rc_layer,
            next_bitrate: None,
            max_bitrate,
            driver_max_bitrate,
            own_rate,
            can_own_rate,
            started: false,
            proven: false,
            fps: cfg.fps,
            rc_layer_h265: qp_limit_layer(None),
            rc_h265,
            vbv_ms,
            constant_qp: 26.clamp(caps.h265.min_qp, caps.h265.max_qp),
            quality_level,
            soft_rc: quirks
                .software_rate_control
                .then(|| SoftRateControl::new(bitrate, cfg.fps, vbv_ms, caps.h265.min_qp, caps.h265.max_qp))
                .or_else(|| {
                    own_rate.then(|| {
                        SoftRateControl::new(bitrate, cfg.fps, vbv_ms, caps.h265.min_qp, caps.h265.max_qp)
                            .bounded(super::EDGE_QP_OFFSET as f64)
                    })
                }),
            layout: Layout { coded_width, coded_height },
            frame_in_gop: 0,
            idr_requested: true,
            dpb_initialised: false,
            quirks,
        };
        if !quirks.reset_with_first_frame {
            if let Err(e) = enc.reset(ctx) {
                enc.started = true;
                enc.failed();
                ctx.wait_idle();
                enc.destroy(ctx);
                return Err(e);
            }
        }
        Ok(enc)
    }

    /// Whether frames go through [`Encoder::submit`] and a finisher thread, so the next
    /// frame converts while this one encodes ([`Quirks::pipelined`]), rather than
    /// [`Encoder::encode`].
    pub fn pipelined(&self) -> bool {
        self.quirks.pipelined
    }

    /// Whether this encoder is the right one for bitrates up to `highest_bps`, or another one
    /// has to be made: whose rate control is used is settled when it is made.
    pub fn suits(&self, highest_bps: u64) -> bool {
        (self.can_own_rate && self.quirks.wants_own_rate(highest_bps, self.driver_max_bitrate)) == self.own_rate
    }

    /// The encoder failed: if it never got a frame out with our own rate control, that is not
    /// tried again and the next one uses the driver's, at the bitrate that allows.
    pub fn failed(&self) {
        if self.own_rate && self.started && !self.proven && !OWN_RATE_FAILED.swap(true, Ordering::AcqRel) {
            log::warn!(
                "H.265 encoder: the driver does not encode with its rate control off; staying at its {:.0} Mbit/s",
                self.driver_max_bitrate as f64 / 1e6
            );
        }
    }

    /// Whether [`Pending::finish_in_parts`] works here ([`Quirks::written_in_order`]).
    pub fn written_in_order(&self) -> bool {
        self.quirks.written_in_order
    }

    /// The next frame will be an IDR (e.g. after the client reports loss).
    pub fn request_idr(&mut self) {
        self.idr_requested = true;
    }

    /// Changes the bitrate from the next frame on, without a new session or an IDR (adaptive
    /// bitrate). With the implementation's rate control this is a rate control command in the
    /// next frame's coding scope; with [`SoftRateControl`] a new target for the QP.
    pub fn set_bitrate(&mut self, bitrate_bps: u64) {
        let bitrate = bitrate_bps.clamp(1_000_000, self.max_bitrate);
        let current = self.next_bitrate.unwrap_or(self.rc_layer.average_bitrate);
        if bitrate == current {
            return;
        }
        self.next_bitrate = Some(bitrate);
        if let Some(rc) = &mut self.soft_rc {
            rc.set_bitrate(bitrate, self.fps, self.vbv_ms);
        }
    }

    /// The rate control state for `layers`. Each layer must have its
    /// `VkVideoEncodeH265RateControlLayerInfoKHR` chained even when it sets no QP limits (the
    /// spec makes it optional): without it NVIDIA's driver fails CBR and VBR with
    /// `VK_ERROR_INITIALIZATION_FAILED` at `vkEndCommandBuffer`.
    fn rate_control_info<'a>(
        &'a self,
        layers: &'a [vk::VideoEncodeRateControlLayerInfoKHR<'a>],
    ) -> vk::VideoEncodeRateControlInfoKHR<'a> {
        let mut rc = vk::VideoEncodeRateControlInfoKHR::default().rate_control_mode(self.rc_mode);
        if self.rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
            && self.rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DEFAULT
        {
            rc = rc.layers(layers).virtual_buffer_size_in_ms(self.vbv_ms).initial_virtual_buffer_size_in_ms(self.vbv_ms);
        }
        rc.p_next = (&raw const self.rc_h265).cast();
        rc
    }

    /// Resets the session and applies rate control (once, before the first frame).
    fn reset(&mut self, ctx: &Context) -> Result<()> {
        let d = &ctx.device;
        let vq = &ctx.video_queue;
        let mut layer = self.rc_layer;
        layer.p_next = (&raw const self.rc_layer_h265).cast();
        let layers = [layer];
        let rc = self.rate_control_info(&layers);
        let begin = vk::VideoBeginCodingInfoKHR::default()
            .video_session(self.session)
            .video_session_parameters(self.params);
        let mut control = vk::VideoCodingControlInfoKHR::default()
            .flags(vk::VideoCodingControlFlagsKHR::RESET | vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL);
        control.p_next = (&raw const rc).cast();
        // SAFETY: recording into our own command buffer; all handles valid.
        unsafe {
            check(
                d.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)),
                "vkBeginCommandBuffer",
            )?;
            (vq.cmd_begin_video_coding_khr)(self.cmd, &begin);
            (vq.cmd_control_video_coding_khr)(self.cmd, &control);
            (vq.cmd_end_video_coding_khr)(self.cmd, &vk::VideoEndCodingInfoKHR::default());
            check(d.end_command_buffer(self.cmd), "vkEndCommandBuffer")?;
            let cmds = [self.cmd];
            check(
                d.queue_submit(ctx.encode_queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence),
                "vkQueueSubmit (reset)",
            )?;
            ctx.wait_fence(self.fence, "encoder reset")?;
        }
        Ok(())
    }

    /// Starts encoding the picture in `src` (in `TRANSFER_DST_OPTIMAL`, written by work that
    /// signals `wait`). The result must be collected with [`Pending::finish`] before the next
    /// submit (they share the bitstream buffer, feedback query and fence).
    pub fn submit(&mut self, ctx: &Context, wait: vk::Semaphore) -> Result<Pending> {
        self.started = true;
        let d = &ctx.device;
        let vq = &ctx.video_queue;
        let idr = std::mem::take(&mut self.idr_requested) || self.frame_in_gop == 0 || self.frame_in_gop >= MAX_GOP;
        if idr {
            self.frame_in_gop = 0;
        }
        let n = self.frame_in_gop;
        let setup_slot = (n % 2) as usize;
        let ref_slot = 1 - setup_slot;
        let poc = n as i32;
        let extent = vk::Extent2D { width: self.layout.coded_width, height: self.layout.coded_height };
        let picture = |view| {
            vk::VideoPictureResourceInfoKHR::default().coded_extent(extent).image_view_binding(view)
        };
        let (src_pic, setup_pic, ref_pic) = (picture(self.src_view), picture(self.dpb_views[setup_slot]), picture(self.dpb_views[ref_slot]));

        let pic_type = if idr {
            StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR
        } else {
            StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P
        };
        let ref_info = |pic_type, poc| StdVideoEncodeH265ReferenceInfo {
            flags: unsafe { std::mem::zeroed() },
            pic_type,
            PicOrderCntVal: poc,
            TemporalId: 0,
        };
        let setup_std = ref_info(pic_type, poc);
        let prev_type = if n == 1 {
            StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_IDR
        } else {
            StdVideoH265PictureType_STD_VIDEO_H265_PICTURE_TYPE_P
        };
        let ref_std = ref_info(prev_type, poc - 1);
        let setup_dpb = vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&setup_std);
        let ref_dpb = vk::VideoEncodeH265DpbSlotInfoKHR::default().std_reference_info(&ref_std);
        let mut setup_slot_info = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(setup_slot as i32)
            .picture_resource(&setup_pic);
        setup_slot_info.p_next = (&raw const setup_dpb).cast();
        let mut ref_slot_info = vk::VideoReferenceSlotInfoKHR::default().slot_index(ref_slot as i32).picture_resource(&ref_pic);
        ref_slot_info.p_next = (&raw const ref_dpb).cast();
        // In vkCmdBeginVideoCoding the slot being (re)written is listed with index -1.
        let mut begin_setup = setup_slot_info;
        begin_setup.slot_index = -1;
        let begin_slots_p = [ref_slot_info, begin_setup];
        let begin_slots_i = [begin_setup];
        let begin_slots: &[vk::VideoReferenceSlotInfoKHR] = if idr { &begin_slots_i } else { &begin_slots_p };

        let mut rps: StdVideoH265ShortTermRefPicSet = unsafe { std::mem::zeroed() };
        let mut lists: StdVideoEncodeH265ReferenceListsInfo = unsafe { std::mem::zeroed() };
        lists.RefPicList0 = [NO_REFERENCE_PICTURE; 15];
        lists.RefPicList1 = [NO_REFERENCE_PICTURE; 15];
        if !idr {
            rps.num_negative_pics = 1;
            rps.delta_poc_s0_minus1[0] = 0;
            rps.used_by_curr_pic_s0_flag = 1;
            lists.num_ref_idx_l0_active_minus1 = 0;
            lists.RefPicList0[0] = ref_slot as u8;
        }
        let mut std_pic: StdVideoEncodeH265PictureInfo = unsafe { std::mem::zeroed() };
        std_pic.pic_type = pic_type;
        std_pic.flags.set_is_reference(1);
        std_pic.flags.set_pic_output_flag(1);
        std_pic.flags.set_IrapPicFlag(idr as u32);
        std_pic.PicOrderCntVal = poc;
        std_pic.pRefLists = &lists;
        std_pic.pShortTermRefPicSet = &rps;

        let mut slice: StdVideoEncodeH265SliceSegmentHeader = unsafe { std::mem::zeroed() };
        slice.flags.set_first_slice_segment_in_pic_flag(1);
        slice.flags.set_slice_loop_filter_across_slices_enabled_flag(1);
        slice.slice_type = if idr {
            StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_I
        } else {
            StdVideoH265SliceType_STD_VIDEO_H265_SLICE_TYPE_P
        };
        slice.MaxNumMergeCand = 5;
        let mut nalu = vk::VideoEncodeH265NaluSliceSegmentInfoKHR::default().std_slice_segment_header(&slice);
        if self.rc_mode == vk::VideoEncodeRateControlModeFlagsKHR::DISABLED {
            nalu.constant_qp = self.soft_rc.as_mut().map_or(self.constant_qp, |rc| rc.pick(idr));
        }
        let nalus = [nalu];
        let h265_pic = vk::VideoEncodeH265PictureInfoKHR::default()
            .nalu_slice_segment_entries(&nalus)
            .std_picture_info(&std_pic);

        let ref_slots = [ref_slot_info];
        let qp_info = qp_map::EncodeInfo {
            s_type: qp_map::ST_ENCODE_INFO,
            p_next: (&raw const h265_pic).cast(),
            quantization_map: self.qp_map.as_ref().map_or(vk::ImageView::null(), |m| m.view),
            extent: self.qp_map.as_ref().map_or_else(vk::Extent2D::default, |m| m.extent),
        };
        let mut encode_info = vk::VideoEncodeInfoKHR::default()
            .dst_buffer(self.bitstream)
            .dst_buffer_offset(0)
            .dst_buffer_range(BITSTREAM_SIZE)
            .src_picture_resource(src_pic)
            .setup_reference_slot(&setup_slot_info);
        if !idr {
            encode_info = encode_info.reference_slots(&ref_slots);
        }
        encode_info.p_next = (&raw const h265_pic).cast();
        if self.qp_map.is_some() {
            encode_info = encode_info.flags(qp_map::ENCODE_WITH_DELTA_MAP);
            encode_info.p_next = (&raw const qp_info).cast();
        }

        // Software rate control in CBR mode: the frame's QP goes in as the layer's QP limits.
        // `rc` is the rate control state in effect (what `begin` must state), `rc_next` this
        // frame's; a change is applied with a control command inside the coding scope.
        let qp_limits = self.soft_rc.as_ref().filter(|_| self.rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DISABLED);
        let next_h265 = qp_limits.map_or(self.rc_layer_h265, |rc| qp_limit_layer(Some(rc.qp(idr))));
        let (mut layer, mut layer_next) = (self.rc_layer, self.rc_layer);
        // A new bitrate (adaptive bitrate) goes in with this frame's rate control command.
        // Without the implementation's rate control (`DISABLED`, `DEFAULT`) only
        // `SoftRateControl` sees it.
        let implementation_rc = self.rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DISABLED
            && self.rc_mode != vk::VideoEncodeRateControlModeFlagsKHR::DEFAULT;
        let new_bitrate = self.next_bitrate.take();
        match new_bitrate {
            Some(b) if implementation_rc => {
                layer_next.average_bitrate = b;
                layer_next.max_bitrate = b;
            }
            Some(b) => {
                // Nothing to tell the implementation; just remember it.
                self.rc_layer.average_bitrate = b;
                self.rc_layer.max_bitrate = b;
            }
            None => {}
        }
        let new_bitrate = new_bitrate.filter(|_| implementation_rc);
        // Chained even without QP limits: see `rate_control_info`.
        layer.p_next = (&raw const self.rc_layer_h265).cast();
        layer_next.p_next = (&raw const next_h265).cast();
        let (layers, layers_next) = ([layer], [layer_next]);
        let rc = self.rate_control_info(&layers);
        let rc_next = self.rate_control_info(&layers_next);
        let mut begin = vk::VideoBeginCodingInfoKHR::default()
            .video_session(self.session)
            .video_session_parameters(self.params)
            .reference_slots(begin_slots);
        // Reset in this command buffer (see `Quirks::reset_with_first_frame`): the session has no rate
        // control state yet, so begin without one and set it with the reset.
        let reset_here = self.quirks.reset_with_first_frame && !self.dpb_initialised;
        if !reset_here {
            begin.p_next = (&raw const rc).cast();
        }
        let control_flags = if reset_here {
            vk::VideoCodingControlFlagsKHR::RESET | vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL
        } else if new_bitrate.is_some() || (qp_limits.is_some() && !same_qp_limits(&next_h265, &self.rc_layer_h265)) {
            vk::VideoCodingControlFlagsKHR::ENCODE_RATE_CONTROL
        } else {
            vk::VideoCodingControlFlagsKHR::empty()
        };
        let mut control = vk::VideoCodingControlInfoKHR::default().flags(control_flags);
        control.p_next = (&raw const rc_next).cast();
        let mut quality = vk::VideoEncodeQualityLevelInfoKHR::default().quality_level(self.quality_level);
        quality.p_next = (&raw const rc_next).cast();
        if reset_here && self.quality_level != 0 {
            control.flags |= vk::VideoCodingControlFlagsKHR::ENCODE_QUALITY_LEVEL;
            control.p_next = (&raw const quality).cast();
        }

        let src_barrier = vk::ImageMemoryBarrier2::default()
            .image(self.src)
            .subresource_range(color_range())
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::VIDEO_ENCODE_SRC_KHR)
            .src_stage_mask(vk::PipelineStageFlags2::NONE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
            .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR);
        let dpb_barrier = vk::ImageMemoryBarrier2::default()
            .image(self.dpb)
            .subresource_range(vk::ImageSubresourceRange { layer_count: 2, ..color_range() })
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::VIDEO_ENCODE_DPB_KHR)
            .src_stage_mask(vk::PipelineStageFlags2::NONE)
            .src_access_mask(vk::AccessFlags2::NONE)
            .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
            .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR | vk::AccessFlags2::VIDEO_ENCODE_WRITE_KHR);
        // The delta map was written from the host before the first submit (which makes host
        // writes visible) and is only read from here on.
        let qp_barrier = vk::ImageMemoryBarrier2::default()
            .image(self.qp_map.as_ref().map_or(vk::Image::null(), |m| m.image))
            .subresource_range(color_range())
            .old_layout(vk::ImageLayout::PREINITIALIZED)
            .new_layout(qp_map::LAYOUT)
            .src_stage_mask(vk::PipelineStageFlags2::HOST)
            .src_access_mask(vk::AccessFlags2::HOST_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::VIDEO_ENCODE_KHR)
            .dst_access_mask(vk::AccessFlags2::VIDEO_ENCODE_READ_KHR);
        let barriers_first_qp = [src_barrier, dpb_barrier, qp_barrier];
        let barriers_first = if self.qp_map.is_some() { &barriers_first_qp[..] } else { &barriers_first_qp[..2] };
        let barriers = [src_barrier];
        let first = !self.dpb_initialised;
        self.dpb_initialised = true;

        if self.quirks.written_in_order {
            // So that what is written can be told from what is not. About 10 us a frame.
            // SAFETY: mapped whole, and idle: the previous encode has been finished.
            unsafe { self.bitstream_ptr.write_bytes(0, self.bitstream_used) };
        }
        let mut pending = Pending {
            device: d.clone(),
            fence: self.fence,
            query_pool: self.query_pool,
            bitstream: self.bitstream_ptr,
            feedback_before: None,
            headers: idr.then(|| self.headers.clone()),
            idr,
            submitted: Instant::now(),
        };

        // SAFETY: recording into our own command buffer (idle: we wait for its fence every
        // frame); all structures outlive the recording calls.
        unsafe {
            // Reset from the host, keeping the encode command buffer to video commands only.
            d.reset_query_pool(self.query_pool, 0, 1);
            pending.feedback_before = pending.feedback().ok();
            check(
                d.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT)),
                "vkBeginCommandBuffer",
            )?;
            d.cmd_pipeline_barrier2(
                self.cmd,
                &vk::DependencyInfo::default().image_memory_barriers(if first { barriers_first } else { &barriers }),
            );
            (vq.cmd_begin_video_coding_khr)(self.cmd, &begin);
            if !control_flags.is_empty() {
                (vq.cmd_control_video_coding_khr)(self.cmd, &control);
            }
            self.rc_layer_h265 = next_h265;
            if let Some(b) = new_bitrate {
                self.rc_layer.average_bitrate = b;
                self.rc_layer.max_bitrate = b;
            }
            d.cmd_begin_query(self.cmd, self.query_pool, 0, vk::QueryControlFlags::empty());
            (ctx.video_encode.cmd_encode_video_khr)(self.cmd, &encode_info);
            d.cmd_end_query(self.cmd, self.query_pool, 0);
            (vq.cmd_end_video_coding_khr)(self.cmd, &vk::VideoEndCodingInfoKHR::default());
            check(d.end_command_buffer(self.cmd), "vkEndCommandBuffer")?;

            let cmds = [self.cmd];
            let waits = [wait];
            let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
            let submit = vk::SubmitInfo::default()
                .command_buffers(&cmds)
                .wait_semaphores(&waits)
                .wait_dst_stage_mask(&stages);
            check(d.queue_submit(ctx.encode_queue, &[submit], self.fence), "vkQueueSubmit (encode)")?;
        }
        self.frame_in_gop += 1;
        // The next frame is converted into the other source image while this one encodes.
        if let Some(spare) = &mut self.spare_src {
            std::mem::swap(&mut self.src, &mut spare.0);
            std::mem::swap(&mut self.src_memory, &mut spare.1);
            std::mem::swap(&mut self.src_view, &mut spare.2);
        }
        pending.submitted = Instant::now();
        Ok(pending)
    }

    /// [`Self::submit`] and [`Pending::finish`]: encodes the picture in `src` and returns the
    /// Annex B bitstream and whether it is an IDR. Blocks until the GPU is done.
    pub fn encode(&mut self, ctx: &Context, wait: vk::Semaphore) -> Result<(Vec<u8>, bool)> {
        let pending = self.submit(ctx, wait)?;
        let idr = pending.idr;
        let out = pending.finish().map_err(|e| {
            if e.lost {
                ctx.mark_lost();
            }
            e.message
        })?;
        self.finished(out.len(), idr);
        Ok((out, idr))
    }

    /// A frame of `bytes` came out of the encoder: for rate control, and for what the next
    /// submit has to clear.
    pub fn finished(&mut self, bytes: usize, idr: bool) {
        self.proven = true;
        // Some more, in case the encoder writes past the end of the frame.
        self.bitstream_used = (bytes + (64 << 10)).min(BITSTREAM_SIZE as usize);
        if let Some(rc) = &mut self.soft_rc {
            rc.update(bytes, idr);
        }
    }

    pub fn destroy(self, ctx: &Context) {
        let d = &ctx.device;
        let vq = &ctx.video_queue;
        // SAFETY: the caller guarantees the GPU is idle.
        unsafe {
            if let Some((image, memory, view)) = self.spare_src {
                d.destroy_image_view(view, None);
                d.destroy_image(image, None);
                d.free_memory(memory, None);
            }
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.pool, None);
            d.destroy_query_pool(self.query_pool, None);
            if let Some(m) = self.qp_map {
                d.destroy_image_view(m.view, None);
                d.destroy_image(m.image, None);
                d.free_memory(m.memory, None);
            }
            d.unmap_memory(self.bitstream_memory);
            d.destroy_buffer(self.bitstream, None);
            d.free_memory(self.bitstream_memory, None);
            for v in self.dpb_views {
                d.destroy_image_view(v, None);
            }
            d.destroy_image(self.dpb, None);
            d.free_memory(self.dpb_memory, None);
            d.destroy_image_view(self.src_view, None);
            d.destroy_image(self.src, None);
            d.free_memory(self.src_memory, None);
            (vq.destroy_video_session_parameters_khr)(d.handle(), self.params, std::ptr::null());
            (vq.destroy_video_session_khr)(d.handle(), self.session, std::ptr::null());
            for m in self.session_memory {
                d.free_memory(m, None);
            }
        }
        drop(self.profile);
    }
}

/// Memory allocated after the delta map. NVIDIA's encoder reads past the end of the map, by more
/// than 256 and at most 512 bytes, though the driver asks for no more memory than the map
/// takes. Where the map ended that close to a page boundary and nothing was mapped after it, the
/// first frame at that size took the GPU device down (on Linux `Xid 31 ... NVENC0 ... FAULT_PTE
/// ACCESS_TYPE_VIRT_READ` in the kernel log): on an RTX 4060, at 36 of the 357 positions of the
/// center resolution and foveation sliders, 100% with 30% among them. 64 KiB is far more than
/// it was seen to read and costs nothing.
const QP_MAP_PADDING: u64 = 64 << 10;

/// Creates the delta map image, linear and host visible, and writes `deltas` (row-major,
/// `extent`) into it directly: implementations need not allow transfers into a quantization
/// map (RADV does not). It starts `PREINITIALIZED`, which keeps the writes; the first encode
/// moves it to the quantization map layout.
fn create_qp_map(ctx: &Context, profile: &Profile, format: vk::Format, extent: vk::Extent2D, deltas: &[i32]) -> Result<QpMap> {
    let d = &ctx.device;
    let mut list = profile.list();
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::LINEAR)
        .usage(qp_map::USAGE_DELTA_MAP)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::PREINITIALIZED)
        .push_next(&mut list);
    let texel = match format {
        vk::Format::R8_SINT => 1,
        vk::Format::R16_SINT => 2,
        _ => 4,
    };
    // SAFETY: valid create infos; the mapping covers the image's memory, and each row is
    // written within the row pitch the implementation reports.
    unsafe {
        let image = check(d.create_image(&info, None), "vkCreateImage (QP map)")?;
        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let memory = match ctx.bind_image_memory_padded(image, host, QP_MAP_PADDING) {
            Ok(m) => m,
            Err(e) => {
                d.destroy_image(image, None);
                return Err(e);
            }
        };
        let fail = |e| {
            d.destroy_image(image, None);
            d.free_memory(memory, None);
            e
        };
        let layout = d.get_image_subresource_layout(
            image,
            vk::ImageSubresource { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, array_layer: 0 },
        );
        let base = check(d.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()), "vkMapMemory (QP map)")
            .map_err(fail)?
            .cast::<u8>()
            .add(layout.offset as usize);
        for (y, row) in deltas.chunks(extent.width as usize).enumerate() {
            let dst = base.add(y * layout.row_pitch as usize);
            for (x, &v) in row.iter().enumerate() {
                let p = dst.add(x * texel);
                match texel {
                    1 => p.write(v as i8 as u8),
                    2 => p.cast::<[u8; 2]>().write_unaligned((v as i16).to_ne_bytes()),
                    _ => p.cast::<[u8; 4]>().write_unaligned(v.to_ne_bytes()),
                }
            }
        }
        d.unmap_memory(memory);
        let view = check(
            d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(color_range()),
                None,
            ),
            "vkCreateImageView (QP map)",
        )
        .map_err(fail)?;
        Ok(QpMap { image, memory, view, extent })
    }
}

fn check_format(ctx: &Context, profile: &Profile, usage: vk::ImageUsageFlags, want: vk::Format) -> Result<()> {
    let mut list = profile.list();
    let info = vk::PhysicalDeviceVideoFormatInfoKHR::default().image_usage(usage).push_next(&mut list);
    let f = &ctx.video_queue_instance.get_physical_device_video_format_properties_khr;
    let mut n = 0u32;
    // SAFETY: Vulkan two-call enumeration with valid pointers.
    unsafe {
        check(f(ctx.pdev, &info, &mut n, std::ptr::null_mut()).result(), "vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
        let mut props = vec![vk::VideoFormatPropertiesKHR::default(); n as usize];
        check(f(ctx.pdev, &info, &mut n, props.as_mut_ptr()).result(), "vkGetPhysicalDeviceVideoFormatPropertiesKHR")?;
        if props.iter().any(|p| p.format == want) {
            Ok(())
        } else {
            Err(format!(
                "encoder does not take {want:?} for {usage:?} (offers {:?})",
                props.iter().map(|p| p.format).collect::<Vec<_>>()
            ))
        }
    }
}

fn bind_session_memory(ctx: &Context, session: vk::VideoSessionKHR) -> Result<Vec<vk::DeviceMemory>> {
    let d = &ctx.device;
    let vq = &ctx.video_queue;
    let mut n = 0u32;
    // SAFETY: two-call enumeration, then allocation and binding of what the driver asked for.
    unsafe {
        check(
            (vq.get_video_session_memory_requirements_khr)(d.handle(), session, &mut n, std::ptr::null_mut()).result(),
            "vkGetVideoSessionMemoryRequirementsKHR",
        )?;
        let mut reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); n as usize];
        check(
            (vq.get_video_session_memory_requirements_khr)(d.handle(), session, &mut n, reqs.as_mut_ptr()).result(),
            "vkGetVideoSessionMemoryRequirementsKHR",
        )?;
        let mut memory = Vec::new();
        // Frees what was allocated if a later allocation or the bind fails.
        let mut undo = super::vk::Undo::new(ctx);
        let mut binds = Vec::new();
        for r in &reqs {
            let req = r.memory_requirements;
            let ty = ctx
                .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| ctx.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty()))
                .ok_or("no memory type for the video session")?;
            let mem = check(
                d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None),
                "vkAllocateMemory (session)",
            )?;
            memory.push(mem);
            undo.push(move |c| c.device.free_memory(mem, None));
            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(r.memory_bind_index)
                    .memory(mem)
                    .memory_offset(0)
                    .memory_size(req.size),
            );
        }
        check(
            (vq.bind_video_session_memory_khr)(d.handle(), session, binds.len() as u32, binds.as_ptr()).result(),
            "vkBindVideoSessionMemoryKHR",
        )?;
        undo.disarm();
        Ok(memory)
    }
}

fn encoded_headers(ctx: &Context, params: vk::VideoSessionParametersKHR) -> Result<Vec<u8>> {
    let mut h265 = vk::VideoEncodeH265SessionParametersGetInfoKHR::default()
        .write_std_vps(true)
        .write_std_sps(true)
        .write_std_pps(true);
    let info = vk::VideoEncodeSessionParametersGetInfoKHR::default()
        .video_session_parameters(params)
        .push_next(&mut h265);
    let f = &ctx.video_encode.get_encoded_video_session_parameters_khr;
    let mut size = 0usize;
    // SAFETY: two-call query with valid pointers.
    unsafe {
        check(
            f(ctx.device.handle(), &info, std::ptr::null_mut(), &mut size, std::ptr::null_mut()).result(),
            "vkGetEncodedVideoSessionParametersKHR",
        )?;
        let mut out = vec![0u8; size];
        check(
            f(ctx.device.handle(), &info, std::ptr::null_mut(), &mut size, out.as_mut_ptr().cast()).result(),
            "vkGetEncodedVideoSessionParametersKHR",
        )?;
        out.truncate(size);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idrs_are_coarser_within_the_limits() {
        let mut rc = SoftRateControl::new(160_000_000, 90.0, 17, 0, 51);
        assert_eq!(rc.qp(true), rc.qp(false) + IDR_QP_OFFSET);
        // Frames far over the target push the QP to its maximum; an IDR may not exceed it.
        for _ in 0..50 {
            rc.update(4_000_000, false);
        }
        assert_eq!((rc.qp(false), rc.qp(true)), (51, 51));
    }

    /// Frame sizes, in frames' worth of the bitrate, of a game whose frames take `need(n)` times
    /// that at QP 28; frame `n` is an IDR where `idr(n)`, and then takes `intra` times as much.
    fn sizes(mut rc: SoftRateControl, frames: usize, intra: f64, need: impl Fn(usize) -> f64, idr: impl Fn(usize) -> bool) -> Vec<f64> {
        (0..frames)
            .map(|n| {
                let idr = idr(n);
                let size = need(n) * if idr { intra } else { 1.0 } * 2f64.powf((28.0 - rc.pick(idr) as f64) / 6.0);
                rc.update((size * rc.target) as usize, idr);
                size
            })
            .collect()
    }

    fn at_200_mbps() -> SoftRateControl {
        SoftRateControl::new(200_000_000, 80.0, 19, 0, 51)
    }

    #[test]
    fn bounded_control_spends_the_bitrate_and_no_more() {
        for need in [0.3, 1.0, 5.0] {
            let s = sizes(at_200_mbps().bounded(8.0), 800, 1.7, |n| need * (1.0 + 0.2 * (n as f64 * 0.7).sin()), |n| n == 0);
            let mean = s[200..].iter().sum::<f64>() / 600.0;
            assert!((0.85..1.05).contains(&mean), "{need}: {mean} of the bitrate");
            assert!(s[200..].iter().all(|x| *x < 1.6), "{need}: {:?}", s[200..].iter().copied().fold(0.0, f64::max));
        }
    }

    #[test]
    fn bounded_control_takes_a_sudden_scene_in_two_frames() {
        // From a dark menu to a song that takes 40 times as much.
        let need = |n: usize| if n < 300 { 0.05 } else { 2.0 };
        let too_large = |rc| sizes(rc, 600, 1.7, need, |n| n == 0)[300..].iter().filter(|s| **s > 2.0).count();
        assert_eq!(too_large(at_200_mbps().bounded(8.0)), 2);
        assert!(too_large(at_200_mbps()) > 2);
        // And is back at the bitrate within half a second.
        let s = sizes(at_200_mbps().bounded(8.0), 600, 1.7, need, |n| n == 0);
        let mean = s[340..].iter().sum::<f64>() / 260.0;
        assert!(mean > 0.85, "{mean}");
        // One large frame alone, a scene cut, is answered like any other.
        let mut rc = at_200_mbps().bounded(8.0);
        let before = rc.pick(false);
        rc.update((4.85 * rc.target) as usize, false);
        assert!(rc.pick(false) <= before + 4);
    }

    #[test]
    fn bounded_control_keeps_idrs_small() {
        // Pictures that hardly change take next to nothing, but an IDR takes them whole.
        let idr = |n: usize| n % 100 == 0;
        let largest = |rc| {
            let s = sizes(rc, 1000, 20.0, |_| 0.4, idr);
            s.iter().enumerate().filter(|(n, _)| *n >= 200 && idr(*n)).map(|(_, s)| *s).fold(0.0, f64::max)
        };
        assert!(largest(at_200_mbps().bounded(8.0)) <= 2.1, "{}", largest(at_200_mbps().bounded(8.0)));
        assert!(largest(at_200_mbps()) > 10.0);
        // An ordinary one stays 3 QP coarser than the frames around it, and no worse.
        let mut rc = at_200_mbps().bounded(8.0);
        rc.qp = 26.0;
        rc.pick(true);
        rc.update((1.2 * rc.target) as usize, true);
        assert_eq!(rc.qp(true), rc.qp(false) + IDR_QP_OFFSET);
    }

    /// AMD's: the QPs chosen before there was a bounded kind.
    #[test]
    fn unbounded_control_is_what_it_was() {
        let mut rc = SoftRateControl::new(160_000_000, 90.0, 17, 0, 51);
        let mut noise = 1u32;
        let (mut qp, mut excess) = (28.0f64, 0.0f64);
        let (target, budget) = (rc.target, rc.budget);
        for n in 0..5000 {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let (idr, bytes) = (n % 300 == 0, 2_000 + (noise >> 8) as usize % 1_500_000);
            assert_eq!(rc.pick(idr), (qp.round() as i32 + if idr { 3 } else { 0 }).min(51));
            rc.update(bytes, idr);
            excess = (excess + bytes as f64 - target).max(0.0);
            let size_term = if idr { 0.0 } else { 3.0 * (bytes as f64 / target).log2() };
            qp = (qp + (size_term + 3.0 * (excess / budget).min(2.0)).clamp(-1.0, 4.0)).clamp(10.0, 51.0);
        }
    }

    #[test]
    fn only_nvidia_above_its_limit_gets_our_own_rate_control() {
        let quirks = |nvidia| Quirks {
            reset_with_first_frame: false,
            software_rate_control: false,
            own_rate_above_max: nvidia,
            sao: false,
            quality_level: 0,
            tuning: vk::VideoEncodeTuningModeKHR::LOW_LATENCY,
            min_cb_log2: 4,
            reference_pattern_flat: false,
            pipelined: true,
            written_in_order: false,
        };
        assert!(quirks(true).wants_own_rate(200_000_000, 120_000_000));
        assert!(!quirks(true).wants_own_rate(120_000_000, 120_000_000));
        assert!(!quirks(false).wants_own_rate(200_000_000, 120_000_000));
    }

    #[test]
    fn finds_how_far_the_encoder_has_written() {
        // A NAL unit with as many zeros as one can have, and an ordinary one.
        let sparse: Vec<u8> = [0, 0, 0, 1, 2, 1].into_iter().chain([0, 0, 3].into_iter().cycle().take(600)).collect();
        let noise: Vec<u8> = [0, 0, 0, 1, 2, 1].into_iter().chain((0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 | 1)).collect();
        for nal in [sparse, noise] {
            let mut memory = vec![0u64; nal.len().div_ceil(8) + 1];
            let len = memory.len() * 8;
            let mem = memory.as_mut_ptr().cast::<u8>();
            let mut last = 0;
            for n in 0..=nal.len() {
                // SAFETY: inside `memory`; `last` is where the search got before.
                let end = unsafe {
                    mem.copy_from(nal.as_ptr(), n);
                    written(mem, len, last)
                };
                assert!(end <= n, "{end} of {n} written");
                // Zeros at the end cannot be told from memory not written yet.
                assert!(n <= 5 || end + 2 >= n, "{end} of {n} written");
                assert!(end >= last);
                last = end;
            }
            assert_eq!(last, nal.len(), "the whole NAL unit");
        }
        // Full to the last byte.
        let memory = [u64::MAX; 4];
        assert_eq!(unsafe { written(memory.as_ptr().cast(), 32, 0) }, 32);
    }
}
