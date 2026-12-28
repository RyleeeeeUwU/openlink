//! Windows backend: WASAPI.
//!
//! Windows cannot create audio devices from user mode, unlike PipeWire: a new output or input
//! device in the Sound settings needs a signed kernel audio driver. So the devices are Steam's
//! own virtual ones, which the GUI installs ([`super::install`]):
//!
//! * **Speakers**: loopback capture of the *default output device*. Whatever plays there is
//!   also streamed to the headset, and the capture follows the default when it changes. While
//!   SteamVR runs it makes "Steam Streaming Speakers" the default (the SteamVR driver names it
//!   as the headset's playback device), so sound goes to the headset only, as with a native
//!   headset; without it the PC's own speakers are streamed too.
//! * **Microphone**: the headset's microphone is *played into* the output side of "Steam
//!   Streaming Microphone"; applications record from its input side, which SteamVR makes the
//!   default microphone. [`crate::config::Settings::microphone_device`] can name another output
//!   device instead, such as a virtual audio cable's ("CABLE Input" for VB-CABLE).
//!
//! WASAPI converts formats and rates (`AUTOCONVERTPCM`); we always see 48 kHz s16, as with
//! PipeWire, and the rest is [`super::Bridge`].

use super::{Bridge, DeviceFormat, Wanted};
use openlink_protocol::audio::{MIC_CHANNELS, SAMPLE_RATE, SPEAKER_CHANNELS};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use super::install;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    PKEY_AudioEngine_DeviceFormat, WAVE_FORMAT_PCM,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};
use windows::Win32::System::Variant::VT_BLOB;

/// How often the devices are checked against what the session wants (and the default output).
const POLL: Duration = Duration::from_millis(200);
/// How often samples are moved. `timeBeginPeriod(1)` makes sleeps this short accurate.
const TICK: Duration = Duration::from_millis(2);
/// WASAPI buffer sizes, in 100 ns units: room for scheduling hiccups.
const BUFFER_HNS: i64 = 50 * 10_000;
/// Microphone audio queued in the cable: enough to ride out a late tick, little enough to add
/// no noticeable latency.
const MIC_FILL: Duration = Duration::from_millis(20);
/// A failed attempt to open the devices is retried this often, so devices installed or
/// enabled meanwhile are picked up.
const RETRY: Duration = Duration::from_secs(5);
/// How often the formats the virtual microphone is set to are checked.
const FORMAT_CHECK: Duration = Duration::from_secs(3);
/// How often the microphone buffer's counters are logged while it plays.
const MIC_LOG: Duration = Duration::from_secs(10);

type WinResult<T> = windows::core::Result<T>;

fn format(channels: usize) -> WAVEFORMATEX {
    let block = (channels * 2) as u16;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * block as u32,
        nBlockAlign: block,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

/// Loopback capture of one output device.
struct Speakers {
    device_id: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// When the last samples arrived; loopback delivers nothing while nothing plays.
    last_data: Option<Instant>,
}

impl Speakers {
    fn open(device: &IMMDevice, device_id: String) -> WinResult<Self> {
        // SAFETY: COM calls on live interfaces with valid arguments.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = format(SPEAKER_CHANNELS);
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &fmt,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self { device_id, client, capture, last_data: None })
        }
    }

    /// Moves what was captured to the headset.
    fn pump(&mut self, bridge: &Bridge) -> WinResult<()> {
        // SAFETY: buffers are used between GetBuffer and ReleaseBuffer only, with the sizes
        // WASAPI reported.
        unsafe {
            loop {
                if self.capture.GetNextPacketSize()? == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize * SPEAKER_CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    bridge.play(std::iter::repeat_n(0i16, n));
                } else {
                    let samples = std::slice::from_raw_parts(data.cast::<i16>(), n);
                    bridge.play(samples.iter().copied());
                }
                self.capture.ReleaseBuffer(frames)?;
                self.last_data = Some(Instant::now());
            }
        }
        // Nothing playing: drop a partly filled packet rather than send it late with the next.
        if self.last_data.is_some_and(|t| t.elapsed() > Duration::from_millis(20)) {
            bridge.play_paused();
            self.last_data = None;
        }
        Ok(())
    }
}

impl Drop for Speakers {
    fn drop(&mut self) {
        // SAFETY: a started client.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// The headset's microphone, played into an output device (a virtual cable).
struct Microphone {
    name: String,
    /// [`crate::config::Settings::microphone_device`] when it was opened.
    setting: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    samples: Vec<i16>,
    /// The level of the microphone side applications record from, when it is Steam Streaming
    /// Microphone's; see [`Microphone::limit_gain`].
    capture_volume: Option<IAudioEndpointVolume>,
    /// The gain was turned down (logged once).
    gain_limited: bool,
}

impl Microphone {
    fn open(device: &IMMDevice, name: String, setting: String) -> WinResult<Self> {
        // SAFETY: COM calls on live interfaces with valid arguments.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = format(MIC_CHANNELS);
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER_HNS,
                0,
                &fmt,
                None,
            )?;
            let render: IAudioRenderClient = client.GetService()?;
            let buffer_frames = client.GetBufferSize()?;
            client.Start()?;
            Ok(Self {
                name,
                setting,
                client,
                render,
                buffer_frames,
                samples: Vec::new(),
                capture_volume: None,
                gain_limited: false,
            })
        }
    }

    /// Keeps Steam Streaming Microphone's recording side at no more than unity gain.
    ///
    /// Its level defaults to +30 dB, the top of its range (Steam's own streaming may set it
    /// there too): the headset's microphone, whose speech peaks around -15 dBFS, came out of
    /// it about 27 dB louder and hard clipped, a hundred thousand clipped samples in 40 s of
    /// talking, which voice chat heard as harsh, barely intelligible distortion. The level is
    /// checked again on every poll, since Steam can raise it while it runs; a lower level the
    /// user chose is left alone.
    fn limit_gain(&mut self) {
        let Some(volume) = &self.capture_volume else { return };
        // SAFETY: plain calls on a live endpoint volume interface.
        let result = unsafe {
            volume.GetMasterVolumeLevel().and_then(|db| {
                if db > 0.0 {
                    volume.SetMasterVolumeLevel(0.0, std::ptr::null()).map(|()| Some(db))
                } else {
                    Ok(None)
                }
            })
        };
        match result {
            Ok(Some(db)) if !self.gain_limited => {
                log::info!("audio: turned \"Microphone ({})\" down from +{db:.0} dB to 0 dB, which clipped the headset's voice", install::MICROPHONE.name);
                self.gain_limited = true;
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("audio: cannot read or set the microphone level: {e}");
                self.capture_volume = None;
            }
        }
    }

    /// Keeps about [`MIC_FILL`] of the headset's microphone queued in the device.
    fn pump(&mut self, bridge: &Bridge) -> WinResult<()> {
        let target = (SAMPLE_RATE as u64 * MIC_FILL.as_millis() as u64 / 1000) as u32;
        // SAFETY: the buffer is written between GetBuffer and ReleaseBuffer only, within the
        // frame count we asked for.
        unsafe {
            let padding = self.client.GetCurrentPadding()?;
            let frames = target.min(self.buffer_frames).saturating_sub(padding);
            if frames == 0 {
                return Ok(());
            }
            self.samples.resize(frames as usize * MIC_CHANNELS, 0);
            bridge.record(&mut self.samples);
            let data = self.render.GetBuffer(frames)?;
            std::ptr::copy_nonoverlapping(self.samples.as_ptr(), data.cast::<i16>(), self.samples.len());
            self.render.ReleaseBuffer(frames, 0)?;
        }
        Ok(())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        // SAFETY: a started client.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[derive(Default)]
struct Devices {
    speakers: Option<Speakers>,
    microphone: Option<Microphone>,
    /// The last attempt failed (and was reported); not retried until what is wanted, the
    /// microphone device setting or the default output changes, or [`RETRY`] passes.
    failed: Option<((Wanted, String, String), Instant, String)>,
}

/// Keeps the timer resolution at 1 ms while audio streams (restored on drop).
struct FineTimer(bool);

impl FineTimer {
    fn set(&mut self, on: bool) {
        if on != self.0 {
            // SAFETY: balanced begin/end calls.
            unsafe {
                if on {
                    timeBeginPeriod(1);
                } else {
                    timeEndPeriod(1);
                }
            }
            self.0 = on;
        }
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        self.set(false);
    }
}

pub fn run(bridge: &Arc<Bridge>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    // SAFETY: COM for this thread; every COM object below lives on it.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(|e| format!("COM: {e}"))?;
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("audio devices: {e}"))?
    };
    log::info!("audio: using WASAPI");
    let mut devices = Devices::default();
    let mut timer = FineTimer(false);
    let mut last_poll: Option<Instant> = None;
    let mut mic_log = (Instant::now(), bridge.mic_stats().0);
    let mut format_checked: Option<Instant> = None;
    let mut formats: Option<MicrophoneFormats> = None;
    while !stop.load(Ordering::Acquire) {
        if last_poll.is_none_or(|t| t.elapsed() >= POLL) {
            last_poll = Some(Instant::now());
            update(bridge, &enumerator, &mut devices);
            timer.set(devices.speakers.is_some() || devices.microphone.is_some());
            if format_checked.is_none_or(|t| t.elapsed() >= FORMAT_CHECK) {
                format_checked = Some(Instant::now());
                let mut now = microphone_formats(bridge, &enumerator);
                if now != formats {
                    let mut problem = None;
                    if let Some(f) = &now {
                        f.log();
                        problem = f.problem();
                    }
                    if problem.is_some() {
                        log::warn!("audio: these formats can make the headset's voice slow and deep: changing them");
                        // The change invalidates open streams; the next poll opens ours again.
                        devices.microphone = None;
                        last_poll = None;
                        match fix_microphone_formats(bridge, &enumerator) {
                            Ok(()) => {
                                now = microphone_formats(bridge, &enumerator);
                                problem = now.as_ref().and_then(MicrophoneFormats::problem);
                                if let Some(f) = &now {
                                    f.log();
                                }
                            }
                            Err(e) => log::error!("audio: cannot change them: {e}"),
                        }
                    }
                    bridge.set_microphone_format(problem);
                    formats = now;
                }
            }
            if mic_log.0.elapsed() >= MIC_LOG {
                // Counted since the last line, so a choppy microphone shows which it is:
                // packets lost on the way, or arriving too unevenly for the buffer.
                let (s, level) = bridge.mic_stats();
                let p = mic_log.1;
                if devices.microphone.is_some() && s.packets > p.packets {
                    log::info!(
                        "audio: microphone buffered {level:.1} ms; {} packets, {} lost, {} late, {} underruns, {} dropped / {} repeated frames",
                        s.packets - p.packets,
                        s.lost - p.lost,
                        s.late - p.late,
                        s.underruns - p.underruns,
                        s.dropped_frames - p.dropped_frames,
                        s.repeated_frames - p.repeated_frames,
                    );
                }
                mic_log = (Instant::now(), s);
            }
        }
        let mut error = None;
        if let Some(s) = &mut devices.speakers {
            if let Err(e) = s.pump(bridge) {
                error = Some(format!("output device capture stopped: {e}"));
                devices.speakers = None;
            }
        }
        if let Some(m) = &mut devices.microphone {
            if let Err(e) = m.pump(bridge) {
                error = Some(format!("microphone playback into \"{}\" stopped: {e}", m.name));
                devices.microphone = None;
            }
        }
        if let Some(e) = error {
            // A device went away (unplugged, disabled, the default changed): the next poll
            // opens it again or reports why it cannot.
            log::warn!("audio: {e}");
            last_poll = None;
        }
        std::thread::sleep(if devices.speakers.is_some() || devices.microphone.is_some() { TICK } else { POLL });
    }
    Ok(())
}

fn device_id(device: &IMMDevice) -> WinResult<String> {
    // SAFETY: GetId returns a CoTaskMem string we free.
    unsafe {
        let id: PWSTR = device.GetId()?;
        let s = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok(s)
    }
}

fn friendly_name(device: &IMMDevice) -> String {
    // SAFETY: plain property read.
    unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_default()
    }
}

/// The active device of `flow` whose name contains `wanted` (case-insensitive).
fn find_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    wanted: &str,
) -> WinResult<Option<(IMMDevice, String)>> {
    let wanted = wanted.to_lowercase();
    // SAFETY: enumeration of active endpoints.
    unsafe {
        let all = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        for i in 0..all.GetCount()? {
            let device = all.Item(i)?;
            let name = friendly_name(&device);
            if name.to_lowercase().contains(&wanted) {
                return Ok(Some((device, name)));
            }
        }
    }
    Ok(None)
}

/// The output device the headset's microphone plays into: the one the setting names, if it
/// names one that exists, else Steam Streaming Microphone's.
fn microphone_output(enumerator: &IMMDeviceEnumerator, setting: &str) -> WinResult<Option<(IMMDevice, String)>> {
    if !setting.trim().is_empty() {
        if let Some(found) = find_device(enumerator, eRender, setting.trim())? {
            return Ok(Some(found));
        }
    }
    find_device(enumerator, eRender, install::MICROPHONE.name)
}

/// What Steam Streaming Microphone's two ends are set to.
#[derive(Debug, PartialEq, Eq)]
struct MicrophoneFormats {
    /// Its name without the end's own: "2- Steam Streaming Microphone" for a second copy.
    device: String,
    output: DeviceFormat,
    input: DeviceFormat,
}

impl MicrophoneFormats {
    /// Always logged: a tester's distorted voice could not be explained from logs without it.
    fn log(&self) {
        log::info!("audio: \"{}\" is set to {} for playback, {} for recording", self.device, self.output, self.input);
    }

    fn problem(&self) -> Option<String> {
        super::microphone_format_problem(&self.device, self.output, self.input)
    }
}

/// The two ends of the virtual microphone the headset's voice goes through, output first, and its
/// name, if it is Steam's (another virtual cable does its own conversion).
fn steam_microphone(bridge: &Bridge, enumerator: &IMMDeviceEnumerator) -> Option<(IMMDevice, IMMDevice, String)> {
    if !bridge.microphone_enabled() {
        return None;
    }
    let (output, name) = microphone_output(enumerator, &bridge.microphone_device()).ok()??;
    if !name.contains(install::MICROPHONE.name) {
        return None;
    }
    // Both ends are named "<kind, in the user's language> (<device>)". A PC can have the device
    // twice: only the input that belongs to our output matters.
    let device = &name[name.find('(')?..];
    let (input, _) = find_device(enumerator, eCapture, device).ok()??;
    Some((output, input, device.trim_matches(['(', ')']).to_string()))
}

/// What they are set to. Read without a headset, too, so that a problem is fixed before anyone hears
/// it.
fn microphone_formats(bridge: &Bridge, enumerator: &IMMDeviceEnumerator) -> Option<MicrophoneFormats> {
    let (output, input, device) = steam_microphone(bridge, enumerator)?;
    Some(MicrophoneFormats { device, output: device_format(&output)?, input: device_format(&input)? })
}

/// Sets both ends to 2 channels, 16 bit, 48000 Hz, which cured a tester's voice.
fn fix_microphone_formats(bridge: &Bridge, enumerator: &IMMDeviceEnumerator) -> WinResult<()> {
    let Some((output, input, _)) = steam_microphone(bridge, enumerator) else { return Ok(()) };
    for end in [output, input] {
        super::policy::set_stereo_format(&device_id(&end)?, SAMPLE_RATE, 16)?;
    }
    Ok(())
}

/// The format a device is set to in the Sound settings. (`GetMixFormat` would not do: it is always
/// 32-bit float.)
fn device_format(device: &IMMDevice) -> Option<DeviceFormat> {
    // SAFETY: a plain property read. The union's `blob` is valid for VT_BLOB, and the format in it is
    // read, unaligned, only if it is all there; `value` frees it when dropped.
    unsafe {
        let value = device.OpenPropertyStore(STGM_READ).ok()?.GetValue(&PKEY_AudioEngine_DeviceFormat).ok()?;
        if value.vt() != VT_BLOB {
            return None;
        }
        let blob = value.Anonymous.Anonymous.Anonymous.blob;
        if blob.pBlobData.is_null() || (blob.cbSize as usize) < size_of::<WAVEFORMATEX>() {
            return None;
        }
        let f = blob.pBlobData.cast::<WAVEFORMATEX>().read_unaligned();
        Some(DeviceFormat { channels: f.nChannels, rate: f.nSamplesPerSec, bits: f.wBitsPerSample })
    }
}

/// For the GUI: the headset audio devices ([`install`]) that are missing, by name; empty when
/// all are there and their outputs open. Being listed is not enough: a device whose driver is
/// broken can be active and still refuse every stream. Runs on a thread of its own, where COM can
/// be set up freely.
pub fn check_devices() -> Result<Vec<&'static str>, String> {
    std::thread::spawn(|| {
        // SAFETY: COM for this short-lived thread; the objects stay on it.
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().map_err(|e| format!("COM: {e}"))?;
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("audio devices: {e}"))?
        };
        let mut missing = Vec::new();
        for (flow, name) in [
            (eRender, install::SPEAKERS.name),
            (eRender, install::MICROPHONE.name),
            (eCapture, install::MICROPHONE.name),
        ] {
            let found = find_device(&enumerator, flow, name).map_err(|e| format!("cannot list audio devices: {e}"))?;
            if found.is_none() && !missing.contains(&name) {
                missing.push(name);
            }
            if let (true, Some((device, _))) = (flow == eRender, found) {
                test_output(&device).map_err(|e| format!("{name} is installed but does not open: {e}"))?;
            }
        }
        Ok(missing)
    })
    .join()
    .unwrap_or_else(|_| Err("audio device check panicked".into()))
}

/// Opens a playback stream on `device` without starting it. A device someone uses exclusively
/// works.
fn test_output(device: &IMMDevice) -> WinResult<()> {
    // SAFETY: plain WASAPI calls; the format outlives the call.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        match client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_HNS,
            0,
            &format(SPEAKER_CHANNELS),
            None,
        ) {
            Err(e) if e.code() == AUDCLNT_E_DEVICE_IN_USE => Ok(()),
            r => r,
        }
    }
}

/// The level control of Steam Streaming Microphone's recording side.
fn capture_volume(enumerator: &IMMDeviceEnumerator) -> Option<IAudioEndpointVolume> {
    let found = find_device(enumerator, eCapture, install::MICROPHONE.name);
    // SAFETY: activation of a live endpoint.
    match found.and_then(|f| f.map(|(dev, _)| unsafe { dev.Activate(CLSCTX_ALL, None) }).transpose()) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("audio: cannot open the microphone level: {e}");
            None
        }
    }
}

/// Opens and closes devices to match what the session wants.
fn update(bridge: &Bridge, enumerator: &IMMDeviceEnumerator, d: &mut Devices) {
    if let Some(m) = &mut d.microphone {
        m.limit_gain();
    }
    let wanted = bridge.wanted();
    let mic_setting = bridge.microphone_device();
    // SAFETY: plain COM call.
    let default = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|dev| Some((device_id(&dev).ok()?, dev)));
    let default_id = default.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();

    // Follow the default output device, as a device chosen in the Sound settings would.
    if d.speakers.as_ref().is_some_and(|s| s.device_id != default_id) {
        log::info!("audio: default output device changed");
        d.speakers = None;
    }
    if d.microphone.as_ref().is_some_and(|m| m.setting != mic_setting) {
        d.microphone = None;
    }
    let have = Wanted { speakers: d.speakers.is_some(), microphone: d.microphone.is_some() };
    let key = (wanted, mic_setting.clone(), default_id.clone());
    if have == wanted || d.failed.as_ref().is_some_and(|(k, t, _)| *k == key && t.elapsed() < RETRY) {
        return;
    }

    let mut errors = Vec::new();
    if wanted.speakers != have.speakers {
        d.speakers = None;
        if wanted.speakers {
            match &default {
                Some((id, dev)) => match Speakers::open(dev, id.clone()) {
                    Ok(s) => {
                        log::info!("audio: streaming the default output device \"{}\" to the headset", friendly_name(dev));
                        d.speakers = Some(s);
                    }
                    Err(e) => errors.push(format!("cannot capture the default output device: {e}")),
                },
                None => errors.push("there is no default output device to stream".to_string()),
            }
        }
    }
    if wanted.microphone != have.microphone {
        d.microphone = None;
        if wanted.microphone {
            match microphone_output(enumerator, &mic_setting) {
                Ok(Some((dev, name))) => {
                    if device_id(&dev).is_ok_and(|id| id == default_id) && wanted.speakers {
                        // It would loop the microphone back into the headset's speakers.
                        errors.push(format!(
                            "\"{name}\" is the default output device; the headset microphone needs a separate one"
                        ));
                    } else {
                        match Microphone::open(&dev, name.clone(), mic_setting.clone()) {
                            Ok(mut m) => {
                                log::info!("audio: headset microphone plays into \"{name}\"");
                                if name.contains(install::MICROPHONE.name) {
                                    m.capture_volume = capture_volume(enumerator);
                                }
                                bridge.record_started();
                                d.microphone = Some(m);
                            }
                            Err(e) => errors.push(format!("cannot play the microphone into \"{name}\": {e}")),
                        }
                    }
                }
                Ok(None) => errors.push(format!(
                    "no \"{}\" output device for the headset microphone{}: install the headset audio \
                     devices in the Audio settings",
                    install::MICROPHONE.name,
                    if mic_setting.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" (nor one named like \"{mic_setting}\")")
                    },
                )),
                Err(e) => errors.push(format!("cannot list audio devices: {e}")),
            }
        }
    }
    let now = Wanted { speakers: d.speakers.is_some(), microphone: d.microphone.is_some() };
    let error = (!errors.is_empty()).then(|| errors.join("; "));
    if let Some(e) = &error {
        // Retries fail the same way until something changes: log that once.
        if d.failed.as_ref().is_none_or(|(_, _, last)| last != e) {
            log::error!("audio: {e}");
        }
    }
    d.failed = error.clone().map(|e| (key, Instant::now(), e));
    bridge.set_status(now, error);
}
