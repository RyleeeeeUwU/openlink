//! Hardware video decode: `AMediaCodec` (low-latency mode) into an `AImageReader`, whose
//! images are GPU buffers the renderer samples directly.
//!
//! The frame number travels through the codec as the presentation timestamp, so the
//! renderer can look up each picture's [`FrameInfo`] (render pose).

use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::media::media_codec::{DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec, MediaCodecDirection};
use ndk::media::media_format::MediaFormat;
use openlink_protocol::time::monotonic_ns;
use openlink_protocol::video::{Frame, FrameInfo};
use openlink_client::pacing::{wait_ns, Correction, Pictures};
use openlink_client::ClientState;
use openlink_protocol::Codec;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Images the reader may hand out at once: the backlog, the one on screen and the ones the GPU
/// may still be reading (see `render::KEEP`), and the decoder's own.
const MAX_IMAGES: i32 = 12;
/// Upper bound on one compressed frame.
const MAX_INPUT_SIZE: i32 = 8 << 20;

/// A decoded picture's metadata and timeline (`time::monotonic_ns`).
#[derive(Debug, Clone, Copy)]
pub struct Picture {
    pub info: FrameInfo,
    pub received_ns: i64,
    pub queued_ns: i64,
    pub decoded_ns: i64,
}

/// What the renderer reads: decoded pictures and their metadata. The codec's threads fill it.
#[derive(Default)]
pub struct Output {
    state: Mutex<State>,
    /// Signalled for every picture that arrives.
    arrived: Condvar,
}

#[derive(Default)]
struct State {
    reader: Option<ImageReader>,
    /// Frames queued into the decoder, oldest first.
    infos: VecDeque<(u32, Picture)>,
    /// Pictures taken from the reader but not shown yet.
    pictures: Pictures<(Image, Picture)>,
    counters: Counters,
}

/// What became of the pictures since the last [`Output::take_counters`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Counters {
    /// Skipped because a newer one was due.
    pub skipped: u32,
    /// With no matching frame info.
    pub unmatched: u32,
    /// Released to the reader by the codec, and collected from it.
    pub released: u32,
    pub collected: u32,
    /// Display frames that waited for a late picture, and those that got it.
    pub waited: u32,
    pub caught: u32,
}

/// Frame numbers further apart than this belong to different server sessions.
const RESTART_DISTANCE: i32 = 300;

// SAFETY: AImageReader is thread-safe; access is serialised by the Mutex anyway.
unsafe impl Send for State {}

impl Output {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The picture for the display frame that started at `woke_ns`, if there is a new one (see
    /// [`Pictures::next`]). One that is a little late is waited for. `period_ns` is the display
    /// frame period, which SteamVR's vsync is locked to.
    pub fn next(&self, woke_ns: i64, period_ns: i64) -> Option<(Image, Picture)> {
        let mut state = self.lock();
        state.collect();
        if state.pictures.worth_waiting() {
            state.counters.waited += 1;
            loop {
                let left = woke_ns + wait_ns(period_ns) - monotonic_ns();
                if left <= 0 {
                    break;
                }
                state = self.arrived.wait_timeout(state, Duration::from_nanos(left as u64)).unwrap().0;
                if !state.pictures.worth_waiting() {
                    state.counters.caught += 1;
                    break;
                }
            }
        }
        state.pictures.next(monotonic_ns(), period_ns)
    }

    /// Drops the image reader once its decoder is gone, and the pictures not shown yet.
    fn close(&self) {
        let mut state = self.lock();
        state.pictures.clear();
        let reader = state.reader.take();
        // Only with the lock released: dropping it waits for its listener, which takes the lock.
        drop(state);
        drop(reader);
    }

    /// See [`Pictures::correction`].
    pub fn correction(&self, period_ns: i64) -> Option<Correction> {
        self.lock().pictures.correction(monotonic_ns(), period_ns)
    }

    pub fn take_counters(&self) -> Counters {
        let mut state = self.lock();
        let skipped = std::mem::take(&mut state.pictures.skipped);
        Counters { skipped, ..std::mem::take(&mut state.counters) }
    }
}

impl State {
    /// Takes every picture the reader has. Called for each one that arrives: the codec's output
    /// surface keeps only one picture waiting and silently replaces it with the next, so
    /// collecting only once per display frame lost a picture whenever two finished within one
    /// frame.
    fn collect(&mut self) {
        while let Some(reader) = self.reader.as_ref() {
            let image = match reader.acquire_next_image() {
                Ok(AcquireResult::Image(i)) => i,
                Ok(_) => break,
                Err(e) => {
                    log::warn!("acquire image: {e:?}");
                    break;
                }
            };
            self.counters.collected += 1;
            match self.picture_for(&image) {
                Some(p) => self.pictures.arrived(p.info.present_ns, monotonic_ns(), (image, p)),
                None => self.counters.unmatched += 1,
            }
        }
    }

    fn picture_for(&mut self, image: &Image) -> Option<Picture> {
        let number = (image.timestamp().ok()? / 1000) as u32;
        // Entries far ahead of this picture are from before a server restart (frame numbers
        // start over): they would block every match.
        self.infos.retain(|(n, _)| (n.wrapping_sub(number) as i32) < RESTART_DISTANCE);
        while self.infos.front().is_some_and(|(n, _)| (n.wrapping_sub(number) as i32) < 0) {
            self.infos.pop_front();
        }
        let mut picture = match self.infos.front() {
            Some(&(n, p)) if n == number => p,
            _ => return None,
        };
        if picture.decoded_ns == 0 {
            picture.decoded_ns = monotonic_ns();
        }
        Some(picture)
    }
}

/// The codec, used by two threads: one feeds it, the other takes what it finishes.
struct Shared(MediaCodec);

// SAFETY: AMediaCodec hands every call to its own thread, and allows one thread waiting for an
// input buffer and one waiting for output at the same time.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

/// A running decoder and the thread that releases its output.
struct Decoder {
    codec: Arc<Shared>,
    /// Width, height and codec.
    made_for: (u32, u32, Codec),
    stop: Arc<AtomicBool>,
    releaser: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.releaser.take() {
            let _ = t.join();
        }
    }
}

pub fn spawn(frames: Receiver<Frame>, client: Arc<Mutex<ClientState>>, output: Arc<Output>) {
    std::thread::Builder::new()
        .name("decoder".into())
        .spawn(move || {
            let mut decoder: Option<Decoder> = None;
            for frame in frames {
                let Some(cfg) = client.lock().unwrap().welcome.clone() else { continue };
                // The coded picture: smaller than the eyes are shown at when foveated.
                let (eye_w, eye_h) = cfg.coded_eye_size();
                let want = (2 * eye_w, eye_h, cfg.codec);
                if decoder.as_ref().is_none_or(|d| d.made_for != want) {
                    if !frame.info.idr {
                        continue; // a new decoder must start at an IDR
                    }
                    decoder = None;
                    output.close();
                    match create(want, &output) {
                        Ok(d) => decoder = Some(d),
                        Err(e) => {
                            log::error!("decoder: {e}");
                            continue;
                        }
                    }
                }
                let codec = &decoder.as_ref().unwrap().codec.0;
                let picture =
                    Picture { info: frame.info, received_ns: frame.received_ns, queued_ns: monotonic_ns(), decoded_ns: 0 };
                // Before the codec has the frame: its output comes on another thread.
                output.lock().infos.push_back((frame.number, picture));
                if let Err(e) = queue(codec, &frame) {
                    log::warn!("decoder input: {e}");
                    output.lock().infos.retain(|(n, _)| *n != frame.number);
                }
            }
            drop(decoder);
            output.close();
        })
        .expect("spawn decoder thread");
}

fn mime(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "video/avc",
        Codec::H265 => "video/hevc",
        Codec::Av1 => "video/av01",
    }
}

/// Codecs this headset can decode in hardware.
pub fn supported() -> Vec<Codec> {
    [Codec::H265, Codec::H264, Codec::Av1]
        .into_iter()
        .filter(|&c| MediaCodec::from_decoder_type(mime(c)).is_some())
        .collect()
}

fn create(wanted: (u32, u32, Codec), output: &Arc<Output>) -> Result<Decoder, String> {
    let (width, height, codec) = wanted;
    let mut reader = ImageReader::new_with_usage(
        width as i32,
        height as i32,
        ImageFormat::PRIVATE,
        HardwareBufferUsage::GPU_SAMPLED_IMAGE,
        MAX_IMAGES,
    )
    .map_err(|e| format!("AImageReader: {e:?}"))?;
    let window = reader.window().map_err(|e| format!("AImageReader window: {e:?}"))?;
    // Pictures are collected the moment they arrive. Looking for them every millisecond
    // instead handed each over half a millisecond late on average, which its margin has to
    // cover, and woke the processor a thousand times a second.
    let listening = Arc::downgrade(output);
    reader
        .set_image_listener(Box::new(move |_| {
            if let Some(output) = listening.upgrade() {
                output.lock().collect();
                output.arrived.notify_all();
            }
        }))
        .map_err(|e| format!("AImageReader listener: {e:?}"))?;
    let decoder = MediaCodec::from_decoder_type(mime(codec)).ok_or_else(|| format!("no {} decoder", mime(codec)))?;
    let mut format = MediaFormat::new();
    format.set_str("mime", mime(codec));
    format.set_i32("width", width as i32);
    format.set_i32("height", height as i32);
    format.set_i32("max-input-size", MAX_INPUT_SIZE);
    format.set_i32("low-latency", 1);
    // Qualcomm's own switches: low latency, and output each picture as soon as it is decoded
    // (decode order) instead of holding one back for reordering we never use. Without the
    // latter the decoder adds a frame of latency.
    format.set_i32("vendor.qti-ext-dec-low-latency.enable", 1);
    format.set_i32("vendor.qti-ext-dec-picture-order.enable", 1);
    format.set_i32("priority", 0);
    format.set_i32("operating-rate", i16::MAX as i32);
    decoder
        .configure(&format, Some(&window), MediaCodecDirection::Decoder)
        .map_err(|e| format!("configure: {e:?}"))?;
    output.lock().reader = Some(reader);
    decoder.start().map_err(|e| format!("start: {e:?}"))?;
    log::info!(
        "decoder: {} {width}x{height} ({})",
        mime(codec),
        decoder.name().unwrap_or_default()
    );
    let (codec, stop) = (Arc::new(Shared(decoder)), Arc::new(AtomicBool::new(false)));
    let releaser = std::thread::Builder::new()
        .name("decoder output".into())
        .spawn({
            let (codec, stop, output) = (codec.clone(), stop.clone(), output.clone());
            move || {
                while !stop.load(Ordering::Acquire) {
                    release(&codec.0, &output);
                }
            }
        })
        .map_err(|e| format!("output thread: {e}"))?;
    Ok(Decoder { codec, made_for: wanted, stop, releaser: Some(releaser) })
}

fn queue(codec: &MediaCodec, frame: &Frame) -> Result<(), String> {
    const BUFFER_FLAG_KEY_FRAME: u32 = 1;
    let mut input = match codec.dequeue_input_buffer(Duration::from_millis(20)) {
        Ok(DequeuedInputBufferResult::Buffer(b)) => b,
        Ok(DequeuedInputBufferResult::TryAgainLater) => return Err("no input buffer free; frame dropped".into()),
        Err(e) => return Err(format!("{e:?}")),
    };
    let dst = input.buffer_mut();
    let n = frame.bitstream.len();
    if n > dst.len() {
        return Err(format!("frame of {n} bytes exceeds the {} byte input buffer", dst.len()));
    }
    // SAFETY: MaybeUninit<u8> and u8 share a layout; we only write.
    unsafe { std::ptr::copy_nonoverlapping(frame.bitstream.as_ptr(), dst.as_mut_ptr().cast::<u8>(), n) };
    let flags = if frame.info.idr { BUFFER_FLAG_KEY_FRAME } else { 0 };
    codec
        .queue_input_buffer(input, 0, n, frame.number as u64, flags)
        .map_err(|e| format!("{e:?}"))
}

/// Waits a moment for the next finished picture and sends it to the image reader.
fn release(codec: &MediaCodec, output: &Output) {
    match codec.dequeue_output_buffer(Duration::from_millis(20)) {
        Ok(DequeuedOutputBufferInfoResult::Buffer(b)) => {
            let number = b.info().presentation_time_us() as u32;
            let now = monotonic_ns();
            let mut state = output.lock();
            state.counters.released += 1;
            if let Some((_, p)) = state.infos.iter_mut().find(|(n, _)| *n == number) {
                p.decoded_ns = now;
            }
            drop(state);
            if let Err(e) = codec.release_output_buffer(b, true) {
                log::warn!("release output: {e:?}");
            }
        }
        // Nothing within the time, or format/buffers changed: nothing to do with surface output.
        Ok(_) => {}
        Err(e) => {
            log::warn!("decoder output: {e:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
