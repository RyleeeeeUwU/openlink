//! Headset session and driver relay.
//!
//! Two threads:
//! * **headset**: receives tracking/input from the headset, rewrites the timestamps into PC
//!   time and forwards them to the driver immediately; runs clock sync. Microphone audio is
//!   queued for the audio service.
//! * **driver**: receives heartbeats and haptics from the SteamVR driver and routes haptics to
//!   the headset.

use crate::abr::{self, Abr};
use crate::config::{ConnectionMode, Settings};
use crate::stats::{self, HeadsetRates, LatencyStats, Stats};
use openlink_protocol::{
    self as proto,
    audio::{self, JitterBuffer},
    clock::{ClockSample, ClockSync},
    time::monotonic_ns,
    Batteries, Codec, FromDriver, HeadsetInfo, HeadsetMessage, HeadsetVideoStats, ServerMessage, StreamConfig,
    ToDriver,
};
use openlink_protocol::net::CloneSocket;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HEADSET_TIMEOUT: Duration = Duration::from_secs(2);
const DRIVER_TIMEOUT: Duration = Duration::from_secs(2);
const CLOCK_PING_WARMUP: Duration = Duration::from_millis(20);
const CLOCK_PING_STEADY: Duration = Duration::from_millis(250);
/// How often a connected headset's `Welcome` is repeated, in case one was lost (the headset
/// only asks with `Hello` until its first one arrives).
const WELCOME_REPEAT: Duration = Duration::from_millis(500);
/// How often the saved settings are checked for a change to a connected headset's stream, so
/// a refresh rate picked in the desktop app or SteamVR applies at once.
const SETTINGS_POLL: Duration = Duration::from_millis(100);
/// How often the headset is reminded that logs are being gathered
/// ([`ServerMessage::LogCapture`]; it stops after `LOG_CAPTURE_TIMEOUT` without one).
const LOG_CAPTURE_REPEAT: Duration = Duration::from_secs(1);
/// Reserve the microphone buffer keeps against Wi-Fi jitter, on top of what the jitter needs.
/// Much more than the game audio's: the headset's Wi-Fi uplink is burstier than its downlink
/// (power saving holds its packets back for tens of milliseconds), and with 10 ms every such
/// burst emptied the buffer, which then played 20 ms or more of silence while it refilled.
/// Voice chat cuts in and out unintelligibly that way, while 40 ms more latency on top of a
/// voice app's own goes unnoticed.
const MIC_MARGIN_MS: u32 = 40;

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub driver_connected: bool,
    /// A driver of another version runs in SteamVR: its protocol version. We cannot talk to it.
    pub driver_mismatch: Option<u16>,
    pub headset: Option<HeadsetStatus>,
    pub last_error: Option<String>,
    pub audio: AudioStatus,
    /// USB cable mode's state (network link, and ADB if allowed); `None` in the other modes.
    pub usb: Option<String>,
    /// How a headset on the cable is connected, while one is.
    pub usb_link: Option<UsbLink>,
    /// Hotspot mode's state and the wireless cards it can use.
    pub hotspot: crate::hotspot::HotspotStatus,
    /// Figures for the statistics window.
    pub stats: Arc<Mutex<Stats>>,
    /// Linux: why SteamVR's dashboard is invisible and how to fix it, when a SteamVR client
    /// renders on another GPU than SteamVR (`steamvr_gpu.rs`).
    pub steamvr_gpu: Option<String>,
    /// VPNs running on this PC, which may keep a headset from connecting (`vpn.rs`).
    pub vpn: crate::vpn::VpnStatus,
}

/// The two ways a headset streams over its USB cable (see `usb.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbLink {
    /// Horizon OS's USB network link (NCM), no developer mode needed.
    NetworkLink,
    /// `adb reverse` tunnel, developer mode.
    Adb,
}

#[derive(Debug, Clone, Default)]
pub struct AudioStatus {
    /// The OpenLink output device exists (a headset that plays audio is connected).
    pub speakers: bool,
    /// The OpenLink microphone exists.
    pub microphone: bool,
    pub error: Option<String>,
    /// Windows: why the headset's voice may sound distorted, and what to do about it, when the
    /// virtual microphone is set to unsuitable formats (`audio::microphone_format_problem`).
    pub microphone_format: Option<String>,
    /// Live signal levels, for the meters in the window.
    pub levels: Arc<AudioLevels>,
}

/// Peak sample levels (0..1) of the headset's audio since the window last looked, kept in
/// atomics because they are updated for every 5 ms packet.
#[derive(Debug, Default)]
pub struct AudioLevels {
    speakers: AtomicU32,
    microphone: AtomicU32,
}

impl AudioLevels {
    /// Notes the peak |sample| of audio going to the headset's speakers.
    pub fn speakers(&self, peak: u16) {
        Self::note(&self.speakers, peak);
    }

    /// Notes s16le samples from the headset's microphone.
    pub fn microphone(&self, pcm: &[u8]) {
        let peak = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b).unsigned_abs())
            .max()
            .unwrap_or(0);
        Self::note(&self.microphone, peak);
    }

    fn note(slot: &AtomicU32, peak: u16) {
        let peak = peak as f32 / 32768.0;
        // f32 bit patterns of non-negative values order like the values themselves.
        slot.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }

    /// Peaks (speakers, microphone) since the last call.
    pub fn take(&self) -> (f32, f32) {
        let take = |a: &AtomicU32| f32::from_bits(a.swap(0, Ordering::Relaxed));
        (take(&self.speakers), take(&self.microphone))
    }
}

#[derive(Debug, Clone)]
pub struct HeadsetStatus {
    pub addr: SocketAddr,
    pub info: HeadsetInfo,
    /// What the headset was told to stream, including the encoded per-eye size.
    pub stream: StreamConfig,
    pub clock_offset_ns: Option<i64>,
    pub min_rtt_ns: Option<i64>,
    pub tracking_hz: f32,
    /// Age of the newest tracking sample when it reached the server.
    pub sample_age_ms: f32,
    /// Present-to-photon latency of the video, as measured by the headset.
    pub photon_latency_ms: Option<f32>,
    /// The headset's last battery report.
    pub battery: Option<Batteries>,
}

struct Shared {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    headset_addr: Mutex<Option<SocketAddr>>,
    /// The headset as described to the driver (see [`driver_info`]).
    headset_info: Mutex<Option<HeadsetInfo>>,
    /// What the connected headset was told to stream.
    stream: Mutex<Option<StreamConfig>>,
    /// Microphone audio from the headset, waiting to be recorded.
    mic: Mutex<JitterBuffer>,
    audio_levels: Arc<AudioLevels>,
    /// Whether the headset needs an IDR (it just connected, or reported lost video), and the
    /// one that answers it.
    idr: Mutex<IdrState>,
    /// When recent frames started going out on the network (present time, send start, both
    /// PC clock), so the headset's report of a frame splits its latency into the PC's share
    /// and the network's. For one sent while it is being encoded, the end of the encode counts.
    sent: Mutex<std::collections::VecDeque<(i64, i64)>>,
    /// The bitrate and parity the video uses now (`abr.rs`).
    abr: Mutex<Abr>,
    stop: AtomicBool,
}

/// How long an IDR asked of the encoder may take to go out before a new loss report asks
/// again anyway (the encoder normally answers within a frame or two; this only covers a
/// request the video pipeline dropped, e.g. while no headset address was known).
const IDR_PENDING_TIMEOUT: Duration = Duration::from_millis(250);

/// Frames an IDR request may be behind the last IDR sent and still be answered by it. Further
/// behind is a restarted frame count (a new video pipeline), not an old request.
const IDR_REQUEST_REORDER: i32 = 300;

/// The headset repeats its IDR request for every frame it loses or drops while it waits, so
/// an IDR that is itself lost is asked for again within a frame. Each IDR is several times a
/// normal frame, so the requests that one already sent or being encoded answers are ignored.
#[derive(Default)]
struct IdrState {
    /// The encoder has yet to take the request ([`HeadsetLink::take_idr_request`]).
    requested: bool,
    /// Since when an IDR has been asked for and has not gone out yet.
    pending: Option<Instant>,
    /// Frame number of the last IDR sent.
    last_sent: Option<u32>,
}

impl IdrState {
    /// Asks for an IDR regardless of what was sent (a new session or stream).
    fn force(&mut self) {
        self.requested = true;
        self.pending = Some(Instant::now());
        self.last_sent = None;
    }

    /// The headset lost or dropped frame `frame` waiting for an IDR. Returns whether that
    /// asked the encoder for a new one.
    fn on_loss(&mut self, frame: u32) -> bool {
        if self.pending.is_some_and(|t| t.elapsed() < IDR_PENDING_TIMEOUT) {
            return false; // the IDR on its way is newer than anything the headset has seen
        }
        let behind = self.last_sent.map(|n| n.wrapping_sub(frame) as i32);
        if behind.is_some_and(|b| (1..IDR_REQUEST_REORDER).contains(&b)) {
            return false; // a frame from before the last IDR, which is still arriving
        }
        self.force();
        true
    }
}

/// What the video and audio services use to reach the headset: the session's own socket, so
/// the headset sees one peer, and the current headset address.
pub struct HeadsetLink {
    sock: UdpSocket,
    shared: Arc<Shared>,
}

impl HeadsetLink {
    pub fn headset(&self) -> Option<SocketAddr> {
        *self.shared.headset_addr.lock().unwrap()
    }

    pub fn send(&self, datagram: &[u8], to: SocketAddr) -> std::io::Result<()> {
        self.sock.send_to(datagram, to).map(|_| ())
    }

    /// Notes that the frame presented at `present_ns` started going out at `send_ns` or, if it
    /// goes out while it is being encoded, was complete then.
    pub fn note_sent(&self, present_ns: i64, send_ns: i64) {
        let mut sent = self.shared.sent.lock().unwrap();
        // A quarter of a second of frames at the highest refresh rate: frames are reported
        // within a few dozen milliseconds of being sent.
        if sent.len() >= 64 {
            sent.pop_front();
        }
        sent.push_back((present_ns, send_ns));
    }

    /// Whether an IDR was requested since the last call.
    pub fn take_idr_request(&self) -> bool {
        std::mem::take(&mut self.shared.idr.lock().unwrap().requested)
    }

    /// Notes that the IDR answering the last request went out as frame `number`.
    pub fn note_idr_sent(&self, number: u32) {
        let mut idr = self.shared.idr.lock().unwrap();
        idr.pending = None;
        idr.last_sent = Some(number);
    }

    /// The bitrate to encode at now: the setting, or less while adaptive bitrate has backed off.
    pub fn video_bitrate_bps(&self) -> u64 {
        self.shared.abr.lock().unwrap().bitrate_bps()
    }

    /// Parity to send with each frame, in percent of its datagrams.
    pub fn fec_percent(&self) -> u8 {
        self.shared.abr.lock().unwrap().fec_percent()
    }

    /// [`Self::fec_percent`] for an IDR.
    pub fn idr_fec_percent(&self) -> u8 {
        self.shared.abr.lock().unwrap().idr_fec_percent()
    }

    /// What the connected headset streams; `None` while none is connected.
    pub fn stream_config(&self) -> Option<StreamConfig> {
        self.shared.stream.lock().unwrap().clone()
    }

    /// Microphone audio received from the headset.
    pub fn mic(&self) -> &Mutex<JitterBuffer> {
        &self.shared.mic
    }

    pub fn audio_levels(&self) -> &AudioLevels {
        &self.shared.audio_levels
    }

    pub fn status(&self) -> &Mutex<Status> {
        &self.shared.status
    }
}

pub struct Session {
    shared: Arc<Shared>,
    sock: UdpSocket,
    threads: Vec<JoinHandle<()>>,
}

impl Session {
    pub fn start(
        status: Arc<Mutex<Status>>,
        settings: Arc<Mutex<Settings>>,
    ) -> std::io::Result<Self> {
        let headset_sock = openlink_protocol::net::bind_udp((Ipv4Addr::UNSPECIFIED, proto::SERVER_PORT))?;
        headset_sock.set_read_timeout(Some(Duration::from_millis(10)))?;
        let driver_sock = openlink_protocol::net::bind_udp((Ipv4Addr::LOCALHOST, proto::SERVER_DRIVER_PORT))?;
        let video_sock = headset_sock.clone_socket()?;
        set_send_buffer(&video_sock, 8 << 20);
        driver_sock.set_read_timeout(Some(Duration::from_millis(100)))?;

        let audio_levels = status.lock().unwrap().audio.levels.clone();
        let abr = Abr::new(settings_max_bps(&settings.lock().unwrap()));
        let shared = Arc::new(Shared {
            audio_levels,
            status,
            settings,
            headset_addr: Mutex::new(None),
            headset_info: Mutex::new(None),
            stream: Mutex::new(None),
            mic: Mutex::new(JitterBuffer::new(audio::MIC_CHANNELS, MIC_MARGIN_MS)),
            idr: Mutex::new(IdrState::default()),
            sent: Mutex::new(std::collections::VecDeque::new()),
            abr: Mutex::new(abr),
            stop: AtomicBool::new(false),
        });

        let headset_thread = {
            let (shared, hs, ds) = (
                shared.clone(),
                headset_sock.clone_socket()?,
                driver_sock.clone_socket()?,
            );
            std::thread::Builder::new()
                .name("headset".into())
                .spawn(move || headset_loop(&shared, hs, ds))?
        };
        let driver_thread = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("driver".into())
                .spawn(move || driver_loop(&shared, driver_sock, headset_sock))?
        };
        log::info!("listening for headsets on UDP {}", proto::SERVER_PORT);
        Ok(Self {
            shared,
            sock: video_sock,
            threads: vec![headset_thread, driver_thread],
        })
    }

    pub fn link(&self) -> std::io::Result<HeadsetLink> {
        Ok(HeadsetLink { sock: self.sock.clone_socket()?, shared: self.shared.clone() })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// A frame is sent as one burst of a few hundred datagrams; the default buffer drops some.
fn set_send_buffer(sock: &UdpSocket, bytes: i32) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: valid socket and option value.
        let r = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const bytes).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        };
        if r != 0 {
            log::warn!("cannot enlarge the UDP send buffer: {}", std::io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{setsockopt, SOCKET, SOL_SOCKET, SO_SNDBUF};
        // SAFETY: valid socket and option value.
        let r = unsafe {
            setsockopt(SOCKET(sock.as_raw_socket() as usize), SOL_SOCKET, SO_SNDBUF, Some(&bytes.to_ne_bytes()))
        };
        if r != 0 {
            log::warn!("cannot enlarge the UDP send buffer: {}", std::io::Error::last_os_error());
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = (sock, bytes);
}

fn driver_addr() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, proto::DRIVER_PORT))
}

fn to_driver(sock: &UdpSocket, msg: &ToDriver) {
    // The driver may simply not be running yet; that is not an error.
    let _ = sock.send_to(&proto::encode(msg), driver_addr());
}

fn stream_config(settings: &Settings, info: &HeadsetInfo) -> StreamConfig {
    use crate::config::CodecPreference;
    let pref = match settings.codec {
        CodecPreference::Auto => None,
        CodecPreference::Fixed(c) => Some(c),
    };
    // A headset without an HEVC decoder gets HEVC anyway: it is the only codec we encode, and
    // its decoder then reports the failure.
    let codec = crate::encoder::negotiate(crate::encoder::CODECS, &info.decoders, pref)
        .unwrap_or(Codec::H265);
    let size = info.stream_size(settings.center_resolution_percent, settings.foveation_band_percent);
    // The configured rate if the headset has it, else its closest one.
    let refresh_rate = info
        .refresh_rates
        .iter()
        .copied()
        .min_by(|a, b| (a - settings.refresh_rate).abs().total_cmp(&(b - settings.refresh_rate).abs()))
        .unwrap_or(settings.refresh_rate);
    StreamConfig {
        codec,
        refresh_rate,
        eye_width: size.eye.0,
        eye_height: size.eye.1,
        foveation: size.foveation,
        bitrate_bps: settings.bitrate_mbps as u64 * 1_000_000,
        speakers: settings.speakers,
        microphone: settings.microphone,
        hotspot: settings.connection == ConnectionMode::Hotspot,
        sharpening: settings.sharpening,
    }
}

/// The headset as SteamVR should see it: its recommended render size is the panel enlarged for
/// the headset's lens ([`HeadsetInfo::render_size`]), as a native headset's is, so SteamVR's
/// 100% matches the panel's pixel density at the center of the view. It depends only on the
/// headset, not on the stream: the driver keeps whatever size SteamVR started with and
/// restarts SteamVR when it changes, which now happens only for a different headset.
fn driver_info(info: &HeadsetInfo) -> HeadsetInfo {
    let (eye_width, eye_height) = info.render_size();
    HeadsetInfo {
        eye_width,
        eye_height,
        ..info.clone()
    }
}

/// Tells the headset at `to` what to stream and the driver what display to present, and
/// records both. `info` is the headset's own `Hello`. Used on connection and again whenever the
/// saved settings change the stream, so the headset, encoder and SteamVR follow them live.
fn welcome(
    shared: &Shared,
    sock: &UdpSocket,
    driver_sock: &UdpSocket,
    to: SocketAddr,
    info: &HeadsetInfo,
    cfg: StreamConfig,
) {
    // The headset switches to the stream's rate on Welcome; everything here (SteamVR, the
    // encoder) runs at that rate, not the one it happened to report.
    let mut info = info.clone();
    info.current_refresh_rate = cfg.refresh_rate;
    let _ = sock.send_to(&proto::encode(&ServerMessage::Welcome(cfg.clone())), to);
    *shared.stream.lock().unwrap() = Some(cfg.clone());
    *shared.headset_addr.lock().unwrap() = Some(to);
    let for_driver = driver_info(&info);
    *shared.headset_info.lock().unwrap() = Some(for_driver.clone());
    to_driver(driver_sock, &ToDriver::HeadsetConnected(for_driver));
    let mut status = shared.status.lock().unwrap();
    match status.headset.as_mut().filter(|h| h.addr == to) {
        // Same session, new settings: keep the clock and tracking figures.
        Some(h) => {
            h.info = info;
            h.stream = cfg;
        }
        None => {
            status.headset = Some(HeadsetStatus {
                addr: to,
                info,
                stream: cfg,
                clock_offset_ns: None,
                min_rtt_ns: None,
                tracking_hz: 0.0,
                sample_age_ms: 0.0,
                photon_latency_ms: None,
                battery: None,
            })
        }
    }
}

fn headset_loop(shared: &Shared, sock: UdpSocket, driver_sock: UdpSocket) {
    let mut buf = [0u8; 2048];
    // The connected headset's `Hello`, to work its stream out again when settings change.
    let mut hello: Option<HeadsetInfo> = None;
    let mut last_welcome = Instant::now();
    let mut last_settings_poll = Instant::now();
    let mut clock = ClockSync::default();
    let mut last_rx = Instant::now();
    // Debug: `OPENLINK_MIC_DUMP=FILE` writes the headset's microphone as it arrives (48 kHz
    // mono s16le, before the jitter buffer), to tell the headset's recording apart from what
    // the PC does to it.
    let mut mic_dump = std::env::var_os("OPENLINK_MIC_DUMP").and_then(|p| match std::fs::File::create(&p) {
        Ok(f) => Some(f),
        Err(e) => {
            log::warn!("cannot create the microphone dump {}: {e}", p.to_string_lossy());
            None
        }
    });
    let mut last_ping = Instant::now();
    let (mut log_capture_sent, mut last_log_capture) = (false, Instant::now());
    let mut rate_window = (Instant::now(), 0u32);
    let mut latency = LatencyMeter::default();
    let stats = shared.status.lock().unwrap().stats.clone();
    // This second's present-to-photon stages, IDR requests and pictures shown, for the
    // statistics window.
    let mut second = SecondStats::default();
    let mut invalid_hmd = 0u32;
    // Controller samples, with angular velocity flagged valid, peak |w| and |v| (diagnostics).
    let mut ctrl_stats = (0u32, 0u32, 0f32, 0f32);

    while !shared.stop.load(Ordering::Acquire) {
        let current = *shared.headset_addr.lock().unwrap();

        if current.is_some() && second.since.elapsed() >= Duration::from_secs(1) {
            second.publish(&mut stats.lock().unwrap());
        }

        if let Some(addr) = current {
            if last_rx.elapsed() > HEADSET_TIMEOUT {
                log::info!("headset {addr} timed out");
                disconnect(shared, &driver_sock, &mut clock);
                continue;
            }
            let interval = if clock.offset_ns().is_some() {
                CLOCK_PING_STEADY
            } else {
                CLOCK_PING_WARMUP
            };
            if last_ping.elapsed() >= interval {
                let _ = sock.send_to(
                    &proto::encode(&ServerMessage::ClockPing { t0: monotonic_ns() }),
                    addr,
                );
                last_ping = Instant::now();
            }
            // Logs being gathered (`logcapture`): ask the headset for its own every second, and
            // say once when it is over (the headset also stops by itself without the repeats).
            let wanted = crate::logcapture::headset_wanted();
            if (wanted || log_capture_sent) && last_log_capture.elapsed() >= LOG_CAPTURE_REPEAT {
                let _ = sock.send_to(&proto::encode(&ServerMessage::LogCapture { active: wanted }), addr);
                log_capture_sent = wanted;
                last_log_capture = Instant::now();
            }
            if let Some(info) = hello.as_ref().filter(|_| last_settings_poll.elapsed() >= SETTINGS_POLL) {
                last_settings_poll = Instant::now();
                let cfg = stream_config(&shared.settings.lock().unwrap(), info);
                let have = shared.stream.lock().unwrap().clone();
                if have.as_ref() != Some(&cfg) {
                    log::info!("settings changed; streaming {cfg:?}");
                    // The headset needs a fresh decoder, which starts at an IDR.
                    shared.idr.lock().unwrap().force();
                    welcome(shared, &sock, &driver_sock, addr, info, cfg);
                    last_welcome = Instant::now();
                } else if let Some(cfg) = have.filter(|_| last_welcome.elapsed() >= WELCOME_REPEAT) {
                    let _ = sock.send_to(&proto::encode(&ServerMessage::Welcome(cfg)), addr);
                    last_welcome = Instant::now();
                }
            }
        }

        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(e) => {
                log::warn!("headset socket: {e}");
                continue;
            }
        };
        let t_rx = monotonic_ns();
        // USB cable mode is wired only: the cable's tunnel reaches this socket from loopback
        // (`usb.rs`), so a headset anywhere else is on Wi-Fi and gets no answer, not even to
        // its discovery broadcasts; one already connected times out.
        let mode = shared.settings.lock().unwrap().connection;
        if !from.ip().is_loopback() && mode == ConnectionMode::Usb {
            continue;
        }
        // Hotspot mode, likewise, only takes headsets on the PC's own hotspot (`hotspot`): one
        // still on the home network gets no answer rather than streaming through the router.
        if mode == ConnectionMode::Hotspot && !shared.status.lock().unwrap().hotspot.accepts(from.ip()) {
            continue;
        }
        if let Some(p) = audio::parse(&buf[..n]) {
            if current == Some(from) && p.stream == audio::Stream::Microphone {
                shared.audio_levels.microphone(p.pcm);
                if let Some(f) = &mut mic_dump {
                    use std::io::Write;
                    let _ = f.write_all(p.pcm);
                }
                shared.mic.lock().unwrap().push(p.seq, p.pcm);
                last_rx = Instant::now();
            }
            continue;
        }
        let msg = match proto::decode::<HeadsetMessage>(&buf[..n]) {
            Ok(m) => m,
            Err(e) => {
                log::debug!("ignoring datagram from {from}: {e}");
                continue;
            }
        };

        if let HeadsetMessage::Hello(info) = &msg {
            if current != Some(from) {
                log::info!("headset {} connected from {from}", info.model);
                clock = ClockSync::default();
                shared.idr.lock().unwrap().force();
                *shared.abr.lock().unwrap() = Abr::new(settings_max_bps(&shared.settings.lock().unwrap()));
            }
            if current != Some(from) {
                shared.mic.lock().unwrap().reset();
                // A new session starts with fresh status (clock sync and all).
                shared.status.lock().unwrap().headset = None;
            }
            let cfg = stream_config(&shared.settings.lock().unwrap(), info);
            welcome(shared, &sock, &driver_sock, from, info, cfg);
            hello = Some(info.clone());
            last_welcome = Instant::now();
            last_rx = Instant::now();
            continue;
        }
        if current != Some(from) {
            // Not our headset, or one still streaming to a previous run of the server: make it
            // start over with Hello.
            if !matches!(msg, HeadsetMessage::Disconnect) {
                let _ = sock.send_to(&proto::encode(&ServerMessage::Disconnect), from);
            }
            continue;
        }
        last_rx = Instant::now();

        match msg {
            HeadsetMessage::Hello(_) => unreachable!(),
            HeadsetMessage::ClockPong { t0, t1, t2 } => {
                if let Some(s) = ClockSample::from_exchange(t0, t1, t2, t_rx) {
                    clock.push(s);
                    if let Some(h) = shared.status.lock().unwrap().headset.as_mut() {
                        h.clock_offset_ns = clock.offset_ns();
                        h.min_rtt_ns = clock.min_rtt_ns();
                    }
                }
            }
            HeadsetMessage::Tracking { sample, .. } => {
                let Some(pc_time) = clock.headset_to_pc(sample.sample_time_ns) else {
                    continue;
                };
                let mut sample = sample;
                sample.sample_time_ns = pc_time;
                if !sample.hmd.flags.is_valid() {
                    invalid_hmd += 1;
                }
                for c in sample.controllers.iter().flatten() {
                    let m = &c.motion;
                    let norm = |v: [f32; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
                    ctrl_stats.0 += 1;
                    if m.flags.has(proto::MotionFlags::ANGULAR_VELOCITY_VALID) {
                        ctrl_stats.1 += 1;
                    }
                    ctrl_stats.2 = ctrl_stats.2.max(norm(m.angular_velocity));
                    ctrl_stats.3 = ctrl_stats.3.max(norm(m.linear_velocity));
                }
                to_driver(&driver_sock, &ToDriver::Tracking(sample));

                rate_window.1 += 1;
                let elapsed = rate_window.0.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    if ctrl_stats.2 > 1.0 {
                        log::info!(
                            "controllers: {} of {} samples with angular velocity; peak {:.1} rad/s, {:.2} m/s",
                            ctrl_stats.1,
                            ctrl_stats.0,
                            ctrl_stats.2,
                            ctrl_stats.3
                        );
                    }
                    ctrl_stats = (0, 0, 0.0, 0.0);
                    if invalid_hmd > 0 {
                        log::warn!("headset sent {invalid_hmd} tracking samples without a valid head pose");
                        invalid_hmd = 0;
                    }
                    if let Some(h) = shared.status.lock().unwrap().headset.as_mut() {
                        h.tracking_hz = rate_window.1 as f32 / elapsed.as_secs_f32();
                        h.sample_age_ms = (t_rx - pc_time) as f32 * 1e-6;
                    }
                    rate_window = (Instant::now(), 0);
                }
            }
            HeadsetMessage::Battery(b) => {
                if let Some(h) = shared.status.lock().unwrap().headset.as_mut() {
                    h.battery = Some(b);
                }
                to_driver(&driver_sock, &ToDriver::Battery(b));
            }
            HeadsetMessage::Controllers(c) => to_driver(&driver_sock, &ToDriver::Controllers(c)),
            HeadsetMessage::PlayArea(a) => to_driver(&driver_sock, &ToDriver::PlayArea(a)),
            HeadsetMessage::FrameDisplayed { present_ns, received_ns, queued_ns, decoded_ns, display_ns } => {
                let Some(received_pc) = clock.headset_to_pc(received_ns) else {
                    continue;
                };
                let stages = [
                    received_pc - present_ns,
                    queued_ns - received_ns,
                    decoded_ns - queued_ns,
                    display_ns - decoded_ns,
                ];
                second.displayed += 1;
                // When it started going out, to tell the PC's share of the first stage from
                // the network's.
                let sent = shared.sent.lock().unwrap().iter().find(|s| s.0 == present_ns).map(|s| s.1);
                if (0..1_000_000_000).contains(&stages.iter().sum::<i64>()) {
                    second.stages.push(stages);
                    if let Some(send_ns) = sent {
                        second.split.push((send_ns - present_ns, received_pc - send_ns));
                    }
                }
                if let Some(seconds) = latency.push(stages) {
                    to_driver(&driver_sock, &ToDriver::PhotonLatency { seconds });
                    if let Some(h) = shared.status.lock().unwrap().headset.as_mut() {
                        h.photon_latency_ms = Some(seconds * 1e3);
                    }
                }
            }
            HeadsetMessage::DisplayPeriod { period_ns } => {
                to_driver(&driver_sock, &ToDriver::DisplayPeriod { period_ns });
            }
            HeadsetMessage::VsyncShift { shift_ns } => {
                to_driver(&driver_sock, &ToDriver::VsyncShift { shift_ns });
            }
            HeadsetMessage::VideoLoss { frame } => {
                if shared.idr.lock().unwrap().on_loss(frame) {
                    log::debug!("headset lost video at frame {frame}");
                    second.idr_requests += 1;
                }
            }
            HeadsetMessage::VideoStats(v) => {
                let second = {
                    let mut stats = stats.lock().unwrap();
                    headset_video_stats(&mut stats, v)
                        .map(|s| abr::Second { network_ms: stats.latency.map(|l| l.network_ms).filter(|&ms| ms > 0.0), ..s })
                };
                if let Some(second) = second {
                    let settings = shared.settings.lock().unwrap().clone();
                    let mut abr = shared.abr.lock().unwrap();
                    let before = abr.bitrate_bps();
                    abr.update(second, settings_max_bps(&settings), settings.adaptive_bitrate, settings.error_correction);
                    if abr.bitrate_bps() < before {
                        log::info!(
                            "adaptive bitrate: {} -> {} Mbps ({} of {} datagrams lost, {} frames lost for good, network {:?} ms)",
                            before / 1_000_000,
                            abr.bitrate_bps() / 1_000_000,
                            second.shards_lost,
                            second.shards,
                            second.lost_frames,
                            second.network_ms
                        );
                    }
                }
            }
            HeadsetMessage::Log { stream, seq, text } => crate::logcapture::headset_log(stream, seq, &text),
            HeadsetMessage::Disconnect => {
                log::info!("headset {from} disconnected");
                disconnect(shared, &driver_sock, &mut clock);
            }
        }
    }
}

/// What the session measures over a second for the statistics window.
struct SecondStats {
    since: Instant,
    /// Per displayed frame, as in [`LatencyMeter`].
    stages: Vec<[i64; 4]>,
    /// Per displayed frame whose send time ([`HeadsetLink::note_sent`]) is known: present to then
    /// (convert, encode and waiting for the sender) and then to complete on the headset (the
    /// network).
    split: Vec<(i64, i64)>,
    displayed: u32,
    idr_requests: u32,
}

impl Default for SecondStats {
    fn default() -> Self {
        Self { since: Instant::now(), stages: Vec::new(), split: Vec::new(), displayed: 0, idr_requests: 0 }
    }
}

impl SecondStats {
    /// Hands the second's figures to the statistics and starts the next.
    fn publish(&mut self, stats: &mut Stats) {
        let secs = self.since.elapsed().as_secs_f32();
        let ms = |f: &dyn Fn(&[i64; 4]) -> i64| {
            let mut v: Vec<f32> = self.stages.iter().map(|s| f(s) as f32 * 1e-6).collect();
            stats::median_p95(&mut v).unwrap_or_default()
        };
        if !self.stages.is_empty() {
            let (total_ms, total_p95_ms) = ms(&|s| s.iter().sum());
            let first_ms = ms(&|s| s[0]).0;
            let split_ms = |f: fn(&(i64, i64)) -> i64| {
                let mut v: Vec<f32> = self.split.iter().map(|s| f(s) as f32 * 1e-6).collect();
                stats::median_p95(&mut v).map(|m| m.0)
            };
            // Without send times (none matched), the first stage stays whole as "PC".
            let (pc_ms, network_ms) = match (split_ms(|s| s.0), split_ms(|s| s.1)) {
                (Some(pc), Some(net)) => (pc, net),
                _ => (first_ms, 0.0),
            };
            stats.latency = Some(LatencyStats {
                frames: self.stages.len(),
                total_ms,
                total_p95_ms,
                pc_ms,
                network_ms,
                decoder_wait_ms: ms(&|s| s[1]).0,
                decode_ms: ms(&|s| s[2]).0,
                display_ms: ms(&|s| s[3]).0,
            });
        } else if self.since.elapsed().as_secs() >= 1 {
            stats.latency = None;
        }
        let h = stats.headset.get_or_insert_with(HeadsetRates::default);
        h.displayed_per_s = self.displayed as f32 / secs;
        h.idr_requests_per_s = self.idr_requests as f32 / secs;
        stats.record();
        *self = Self::default();
    }
}

/// The bitrate setting, in bits a second.
fn settings_max_bps(s: &Settings) -> u64 {
    s.bitrate_mbps as u64 * 1_000_000
}

/// Turns the headset's running video counters into rates over the time since its last report;
/// returns the differences, for adaptive bitrate (`None` for the first report).
fn headset_video_stats(stats: &mut Stats, v: HeadsetVideoStats) -> Option<abr::Second> {
    let h = stats.headset.get_or_insert_with(HeadsetRates::default);
    let now = Instant::now();
    let mut second = None;
    if let Some(at) = h.at {
        let secs = (now - at).as_secs_f32().max(0.1);
        let last = h.last;
        // A restarted headset app counts from 0 again: nothing to compare with.
        if v.frames >= last.frames {
            let rate = |a: u64, b: u64| a.saturating_sub(b) as f32 / secs;
            h.received_per_s = rate(v.frames, last.frames);
            h.lost_per_s = rate(v.lost_frames, last.lost_frames);
            h.dropped_per_s = rate(v.dropped_frames, last.dropped_frames);
            h.overflow_per_s = rate(v.decoder_overflows, last.decoder_overflows);
            h.shard_loss_percent = if v.shards > last.shards {
                v.shards_lost.saturating_sub(last.shards_lost) as f32 * 100.0 / (v.shards - last.shards) as f32
            } else {
                0.0
            };
            h.recovered_per_s = rate(v.recovered_frames, last.recovered_frames);
            second = Some(abr::Second {
                frames: v.frames - last.frames,
                lost_frames: v.lost_frames.saturating_sub(last.lost_frames),
                shards: v.shards.saturating_sub(last.shards),
                shards_lost: v.shards_lost.saturating_sub(last.shards_lost),
                network_ms: None,
            });
        }
    }
    h.last = v;
    h.at = Some(now);
    second
}

/// Smooths per-frame present-to-photon latencies (median over a window) and decides when
/// SteamVR's prediction horizon needs updating.
#[derive(Default)]
struct LatencyMeter {
    /// Per frame: present -> received (encode + network), received -> queued into the
    /// decoder, queued -> decoded, decoded -> photons.
    window: Vec<[i64; 4]>,
    applied: Option<f32>,
    last_log: Option<Instant>,
}

impl LatencyMeter {
    const WINDOW: usize = 180;
    /// Changes smaller than this are not worth re-telling SteamVR.
    const HYSTERESIS_S: f32 = 0.002;

    /// Returns a new latency (seconds) to apply, when it moved enough.
    fn push(&mut self, stages: [i64; 4]) -> Option<f32> {
        let total: i64 = stages.iter().sum();
        if !(0..1_000_000_000).contains(&total) {
            return None; // clock not converged yet, or nonsense
        }
        self.window.push(stages);
        if self.window.len() < Self::WINDOW {
            return None;
        }
        let window = std::mem::take(&mut self.window);
        let median_ms = |f: &dyn Fn(&[i64; 4]) -> i64| {
            let mut v: Vec<i64> = window.iter().map(f).collect();
            v.sort_unstable();
            v[v.len() / 2] as f32 * 1e-6
        };
        let total_ms = median_ms(&|s| s.iter().sum());
        let median = total_ms * 1e-3;
        if self.last_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
            log::info!(
                "present-to-photon {total_ms:.1} ms (medians: encode+network {:.1}, wait for decoder {:.1}, decode {:.1}, render + display {:.1})",
                median_ms(&|s| s[0]),
                median_ms(&|s| s[1]),
                median_ms(&|s| s[2]),
                median_ms(&|s| s[3]),
            );
            self.last_log = Some(Instant::now());
        }
        if self.applied.is_some_and(|a| (a - median).abs() < Self::HYSTERESIS_S) {
            return None;
        }
        self.applied = Some(median);
        Some(median)
    }
}

fn disconnect(shared: &Shared, driver_sock: &UdpSocket, clock: &mut ClockSync) {
    *shared.headset_addr.lock().unwrap() = None;
    *shared.headset_info.lock().unwrap() = None;
    *shared.stream.lock().unwrap() = None;
    shared.mic.lock().unwrap().reset();
    {
        let mut status = shared.status.lock().unwrap();
        status.headset = None;
        status.stats.lock().unwrap().headset_gone();
    }
    *clock = ClockSync::default();
    to_driver(driver_sock, &ToDriver::HeadsetDisconnected);
}

fn driver_loop(shared: &Shared, sock: UdpSocket, headset_sock: UdpSocket) {
    let mut buf = [0u8; 2048];
    let mut last_heartbeat: Option<Instant> = None;
    let mut mismatch: Option<(Instant, u16)> = None;
    let mut sent_settings = None;

    while !shared.stop.load(Ordering::Acquire) {
        let alive = last_heartbeat.is_some_and(|t| t.elapsed() < DRIVER_TIMEOUT);
        {
            let mut st = shared.status.lock().unwrap();
            st.driver_connected = alive;
            st.driver_mismatch = mismatch.filter(|(t, _)| t.elapsed() < DRIVER_TIMEOUT).map(|(_, peer)| peer);
        }
        // At once when something changed; the heartbeat below repeats it.
        let settings = shared.settings.lock().unwrap().driver();
        if alive && sent_settings != Some(settings) {
            to_driver(&sock, &ToDriver::Settings(settings));
            sent_settings = Some(settings);
        }

        let msg = match sock.recv_from(&mut buf) {
            Ok((n, from)) if from.ip().is_loopback() => proto::decode::<FromDriver>(&buf[..n]),
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(e) => {
                log::warn!("driver socket: {e}");
                continue;
            }
        };
        match msg {
            Ok(FromDriver::Heartbeat) => {
                if !alive {
                    log::info!("SteamVR driver connected");
                    // The driver (re)started after the headset connected: replay the headset info.
                    if let Some(info) = shared.headset_info.lock().unwrap().clone() {
                        to_driver(&sock, &ToDriver::HeadsetConnected(info));
                    }
                }
                last_heartbeat = Some(Instant::now());
                to_driver(&sock, &ToDriver::Settings(settings));
            }
            Ok(FromDriver::RefreshRate { hz }) => {
                // Saved like a rate picked in the window; the headset loop applies it.
                let mut settings = shared.settings.lock().unwrap();
                if (settings.refresh_rate - hz).abs() >= 0.5 {
                    log::info!("refresh rate set to {hz} Hz in SteamVR");
                    settings.refresh_rate = hz;
                    if let Err(e) = settings.save() {
                        log::error!("could not save settings: {e}");
                    }
                }
            }
            Ok(FromDriver::Stats(s)) => {
                let stats = shared.status.lock().unwrap().stats.clone();
                stats.lock().unwrap().driver = Some((Instant::now(), s));
            }
            Ok(FromDriver::Haptics(h)) => {
                if let Some(addr) = *shared.headset_addr.lock().unwrap() {
                    let _ = headset_sock.send_to(&proto::encode(&ServerMessage::Haptics(h)), addr);
                }
            }
            Err(proto::DecodeError::Version { peer }) => {
                if mismatch.is_none_or(|(_, p)| p != peer) {
                    log::warn!("SteamVR runs an OpenLink driver of another version (protocol {peer}, ours {})", proto::PROTOCOL_VERSION);
                }
                mismatch = Some((Instant::now(), peer));
            }
            Err(e) => log::debug!("bad driver datagram: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(idr: &mut IdrState, number: u32) {
        idr.requested = false;
        idr.pending = None;
        idr.last_sent = Some(number);
    }

    #[test]
    fn idr_requests_answered_by_one_on_its_way_are_ignored() {
        let mut idr = IdrState::default();
        assert!(idr.on_loss(10));
        assert!(idr.requested);
        // The headset keeps reporting every frame it drops until the IDR arrives.
        idr.requested = false;
        assert!(!idr.on_loss(11) && !idr.on_loss(12));
        sent(&mut idr, 14);
        // Frames sent before the IDR are still arriving.
        assert!(!idr.on_loss(13));
        assert!(!idr.requested);
    }

    #[test]
    fn lost_idr_is_asked_for_again() {
        let mut idr = IdrState::default();
        assert!(idr.on_loss(10));
        sent(&mut idr, 14);
        // The IDR was lost too: the next frame dropped after it asks again.
        assert!(idr.on_loss(15));
        assert!(idr.requested);
    }

    #[test]
    fn restarted_frame_count_still_gets_an_idr() {
        let mut idr = IdrState::default();
        sent(&mut idr, 100_000);
        assert!(idr.on_loss(3));
    }

    #[test]
    fn request_the_pipeline_dropped_is_repeated() {
        let mut idr = IdrState::default();
        assert!(idr.on_loss(10));
        idr.pending = Some(Instant::now() - IDR_PENDING_TIMEOUT);
        assert!(idr.on_loss(40));
    }
}
