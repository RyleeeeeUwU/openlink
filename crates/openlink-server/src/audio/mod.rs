//! Headset audio on the PC.
//!
//! While a headset is connected the PC gets two audio devices, both named "OpenLink":
//!
//! * an **output** device: whatever plays on it is streamed to the headset's speakers;
//! * an **input** device: the headset's microphone.
//!
//! They appear in the system sound settings like any plugged-in headset, and disappear again
//! when the headset leaves, so sound falls back to the previous device. The desktop
//! remembers the choice by device name, so picking OpenLink once sticks across connections.
//!
//! The platform half (creating the devices, moving samples in and out of them) lives in a
//! backend: PipeWire on Linux, WASAPI on Windows. Everything else (packetizing, the
//! microphone's jitter buffer) is shared in [`Bridge`].
//!
//! Windows cannot create devices from user mode, so there the devices are Steam's virtual
//! "Steam Streaming Speakers" and "Steam Streaming Microphone", which the GUI installs
//! ([`install`]); see [`windows`].

#[cfg(windows)]
pub mod install;
#[cfg(target_os = "linux")]
mod pipewire;
#[cfg(windows)]
mod policy;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use windows::check_devices;

use crate::config::Settings;
use crate::session::HeadsetLink;
use openlink_protocol::audio::{self, Packetizer};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Shown in the system's device lists.
#[cfg(target_os = "linux")]
pub const DEVICE_DESCRIPTION: &str = "OpenLink";

/// What the speakers setting does, for the GUI.
pub const SPEAKERS_HINT: &str = if cfg!(windows) {
    "What plays on the default output device is heard in the headset. While SteamVR runs, it \
     makes \"Steam Streaming Speakers\" the default output, so sound plays in the headset only"
} else {
    "Adds an \"OpenLink\" output device; what plays on it is heard in the headset"
};
/// What the microphone setting does, for the GUI.
pub const MICROPHONE_HINT: &str = if cfg!(windows) {
    "The headset's microphone becomes \"Microphone (Steam Streaming Microphone)\", which SteamVR \
     makes the default microphone while it runs"
} else {
    "Adds an \"OpenLink\" input device carrying the headset's microphone"
};

/// The format an audio device is set to (Windows: the Advanced tab of its properties).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceFormat {
    pub channels: u16,
    pub rate: u32,
    pub bits: u16,
}

impl std::fmt::Display for DeviceFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} channel, {} bit, {} Hz", self.channels, self.bits, self.rate)
    }
}

/// Windows: what to tell the user when the two ends of Steam Streaming Microphone, the output we
/// play the headset's voice into and the input applications record it from, are set to formats
/// that distort it. `device` is its name, the same on both ends.
///
/// The device joins its ends like a cable but seems to hand the bytes over as they are, without
/// converting between their formats. A tester's voice came out slow and deep with the output at
/// 32 bit and the input at 16 bit: twice the bytes for each frame, so read at half the speed. One
/// channel on the input does the same (others who stream a microphone through it found that), so
/// anything that differs is a problem. The backend corrects it by itself, so this is only seen when
/// it could not.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn microphone_format_problem(device: &str, output: DeviceFormat, input: DeviceFormat) -> Option<String> {
    if output == input && input.channels != 1 {
        return None;
    }
    Some(format!(
        "\"{device}\" is set to {output} for playback and {input} for recording, which can make your voice sound \
         slow and deep. OpenLink could not change that itself. Press Win+R and run `mmsys.cpl`. On both the Playback and the Recording tab, double-click \
         that device and pick the same 2 channel, 16 bit, 48000 Hz format on its Advanced tab. Then restart the apps that \
         use the microphone."
    ))
}

/// Windows: which of several copies of one of Steam's audio devices to keep, given each one's
/// instance ID and whether it works. A working one first; then the one named as Steam names its own
/// (`<hardware ID>\0000`), which Steam could otherwise add again.
#[cfg_attr(not(windows), allow(dead_code))]
fn device_to_keep(hardware_id: &str, devices: &[(&str, bool)]) -> Option<usize> {
    let steams = |instance: &str| {
        instance.rsplit_once('\\').is_some_and(|(name, _)| name.eq_ignore_ascii_case(hardware_id))
    };
    (0..devices.len()).min_by_key(|&i| {
        let (instance, works) = devices[i];
        (!works, !steams(instance), instance)
    })
}

/// Which devices should exist right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Wanted {
    pub speakers: bool,
    pub microphone: bool,
}

/// What a backend talks to: the headset session, with audio in the protocol's formats
/// ([`audio::SAMPLE_RATE`], interleaved s16).
pub struct Bridge {
    link: HeadsetLink,
    speakers: Mutex<Packetizer>,
    #[cfg_attr(not(windows), allow(dead_code))]
    settings: Arc<Mutex<Settings>>,
}

impl Bridge {
    /// Windows: the output device the headset's microphone plays into, if not Steam Streaming
    /// Microphone's.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn microphone_device(&self) -> String {
        self.settings.lock().unwrap().microphone_device.clone()
    }

    /// Devices follow the connected headset and what it was told to stream.
    pub fn wanted(&self) -> Wanted {
        self.link
            .stream_config()
            .map(|c| Wanted { speakers: c.speakers, microphone: c.microphone })
            .unwrap_or_default()
    }

    /// Sends game audio ([`audio::SPEAKER_CHANNELS`] interleaved) to the headset.
    pub fn play(&self, samples: impl IntoIterator<Item = i16>) {
        let Some(addr) = self.link.headset() else { return };
        let mut peak = 0u16;
        let samples = samples.into_iter().inspect(|s| peak = peak.max(s.unsigned_abs()));
        self.speakers.lock().unwrap().push(samples, |d| {
            let _ = self.link.send(d, addr);
        });
        self.link.audio_levels().speakers(peak);
    }

    /// Game audio paused: drop a partly filled packet rather than send it late with the next.
    pub fn play_paused(&self) {
        self.speakers.lock().unwrap().flush();
    }

    /// Fills `out` ([`audio::MIC_CHANNELS`] interleaved) with microphone audio, silence where
    /// there is none.
    pub fn record(&self, out: &mut [i16]) {
        self.link.mic().lock().unwrap().pop(out);
    }

    /// The microphone buffer's counters and how much it holds (ms), for the log.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn mic_stats(&self) -> (audio::JitterStats, f32) {
        let jb = self.link.mic().lock().unwrap();
        (jb.stats, jb.level() as f32 * 1e3 / audio::SAMPLE_RATE as f32)
    }

    /// Recording (re)started: drop whatever piled up while nobody listened.
    pub fn record_started(&self) {
        self.link.mic().lock().unwrap().reset();
    }

    /// Windows: whether the headset's microphone is to be streamed at all.
    #[cfg(windows)]
    pub fn microphone_enabled(&self) -> bool {
        self.settings.lock().unwrap().microphone
    }

    /// Windows: what [`microphone_format_problem`] found.
    #[cfg(windows)]
    pub fn set_microphone_format(&self, problem: Option<String>) {
        self.link.status().lock().unwrap().audio.microphone_format = problem;
    }

    pub fn set_status(&self, wanted: Wanted, error: Option<String>) {
        let mut st = self.link.status().lock().unwrap();
        st.audio.speakers = wanted.speakers;
        st.audio.microphone = wanted.microphone;
        st.audio.error = error;
    }
}

pub struct AudioService {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioService {
    pub fn start(link: HeadsetLink, settings: Arc<Mutex<Settings>>) -> std::io::Result<Self> {
        let bridge =
            Arc::new(Bridge { link, speakers: Mutex::new(Packetizer::new(audio::Stream::Speakers)), settings });
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new().name("audio".into()).spawn(move || {
                if let Err(e) = run(&bridge, &stop) {
                    log::error!("audio: {e}");
                    bridge.set_status(Wanted::default(), Some(e));
                }
            })?
        };
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Runs the platform backend until `stop`.
fn run(bridge: &Arc<Bridge>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return pipewire::run(bridge, stop);
    #[cfg(windows)]
    return windows::run(bridge, stop);
    #[allow(unreachable_code)]
    {
        let _ = (bridge, stop);
        Err("audio is not supported on this platform yet".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_working_copy_and_rather_steams() {
        let keep = |devices: &[(&str, bool)]| device_to_keep(r"ROOT\SteamStreamingSpeakers", devices);
        let (ours, steams) = (r"ROOT\MEDIA\0001", r"ROOT\STEAMSTREAMINGSPEAKERS\0000");
        assert_eq!(keep(&[]), None);
        assert_eq!(keep(&[(ours, true)]), Some(0));
        assert_eq!(keep(&[(ours, true), (steams, true)]), Some(1), "a tester's");
        assert_eq!(keep(&[(steams, true), (ours, true)]), Some(0));
        assert_eq!(keep(&[(ours, true), (steams, false)]), Some(0), "Steam's is disabled or broken");
        assert_eq!(keep(&[(ours, false), (steams, false)]), Some(1));
        assert_eq!(keep(&[(r"ROOT\MEDIA\0002", true), (ours, true)]), Some(1), "the first of two of ours");
    }

    #[test]
    fn reports_formats_that_distort_the_voice() {
        let format = |channels, rate, bits| DeviceFormat { channels, rate, bits };
        let problem = |output, input| microphone_format_problem("Steam Streaming Microphone", output, input);
        assert_eq!(problem(format(2, 48_000, 16), format(2, 48_000, 16)), None);
        assert!(problem(format(2, 48_000, 32), format(2, 48_000, 16)).is_some(), "a tester's");
        assert!(problem(format(2, 48_000, 16), format(1, 48_000, 16)).is_some());
        assert!(problem(format(1, 48_000, 16), format(1, 48_000, 16)).is_some());
        let text = problem(format(2, 96_000, 24), format(2, 48_000, 24)).unwrap();
        assert!(text.contains("2 channel, 24 bit, 96000 Hz for playback"), "{text}");
    }
}
