//! Platform-independent headset client.
//!
//! The Quest app supplies a [`TrackingSource`] backed by OpenXR; the `mock-headset` binary
//! supplies a synthetic one so the whole PC side can be exercised without a headset.
//!
//! Threading mirrors what the real app needs:
//! * the **tracking thread** (the caller of [`Client::run`]) samples at a fixed high rate and
//!   sends immediately;
//! * a **receive thread** answers clock pings the instant they arrive, so the `t1`/`t2`
//!   timestamps are not inflated by waiting for the next tracking tick. It also reassembles
//!   the video stream and hands complete frames to [`Client::video_frames`], and queues game
//!   audio for [`Client::speakers`].
//!
//! The microphone goes the other way through [`Client::microphone`], from whatever thread the
//! platform records on.

pub mod head;
pub mod pacing;
pub mod status;

use openlink_protocol::{
    self as proto,
    audio::{self, JitterBuffer, Packetizer},
    time::monotonic_ns,
    video, Batteries, ControllerModel, HapticPulse, HeadsetInfo, HeadsetMessage, HeadsetVideoStats,
    PlayArea, ServerMessage, StreamConfig, TrackingSample,
};
use openlink_protocol::net::CloneSocket;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub trait TrackingSource {
    fn info(&self) -> HeadsetInfo;
    /// Sample every device **at** `time_ns` (headset clock). No forward prediction.
    fn sample(&mut self, time_ns: i64) -> TrackingSample;
    fn haptics(&mut self, _pulse: HapticPulse) {}
    /// Read every [`STATUS_PERIOD`] on the tracking thread, so it must be quick; `None` if
    /// this source has no batteries to report.
    fn battery(&mut self) -> Option<Batteries> {
        None
    }
    /// The controllers in use (left, right), read every [`STATUS_PERIOD`]; `None` if this
    /// source cannot tell.
    fn controllers(&mut self) -> Option<[Option<ControllerModel>; 2]> {
        None
    }
    /// The boundary in tracking space, read every [`STATUS_PERIOD`] and checked for changes on
    /// every sample, so it must be quick; `None` while the headset has none.
    fn play_area(&mut self) -> Option<PlayArea> {
        None
    }
}

/// How often the battery and controllers are reported. They change slowly, and resending
/// regularly also makes up for a lost datagram.
pub const STATUS_PERIOD: Duration = Duration::from_secs(5);
/// How often the video counters are reported, for the desktop app's statistics.
pub const STATS_PERIOD: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Default)]
pub struct ClientState {
    pub welcome: Option<StreamConfig>,
    pub video: video::ReassemblyStats,
    /// Complete frames dropped because the consumer of [`Client::video_frames`] fell behind.
    pub video_overflow: u64,
    /// When the server last asked for the headset's log ([`ServerMessage::LogCapture`]).
    pub log_capture: Option<Instant>,
    /// When the server last showed that it is there and takes us: its clock pings (four a
    /// second) and `Welcome`s (two) count, video does not need to.
    pub last_heard: Option<Instant>,
}

impl ClientState {
    /// Whether the desktop app is gathering logs and wants the headset's
    /// ([`Client::log_sender`]).
    pub fn log_capture_requested(&self) -> bool {
        self.welcome.is_some() && self.log_capture.is_some_and(|t| t.elapsed() < proto::LOG_CAPTURE_TIMEOUT)
    }
}

/// Frames waiting for the decoder. More than this and the oldest are of no use anyway.
const VIDEO_QUEUE: usize = 4;
/// How often the receive thread looks whether the client is gone while nothing arrives.
const RX_POLL: Duration = Duration::from_millis(250);
/// Reserve the game audio buffer keeps against Wi-Fi jitter, on top of what the jitter needs.
const SPEAKER_MARGIN_MS: u32 = 10;

pub struct Client {
    sock: UdpSocket,
    server: SocketAddr,
    state: Arc<Mutex<ClientState>>,
    haptics: Receiver<HapticPulse>,
    video: Option<Receiver<video::Frame>>,
    speakers: Arc<Mutex<JitterBuffer>>,
    /// Testing: video datagrams to throw away, in millionths ([`Client::simulate_video_loss`]).
    video_loss_ppm: Arc<std::sync::atomic::AtomicU32>,
    give_up_after: Option<Duration>,
    /// Ends the receive thread, and with it the video frames' channel.
    closed: Arc<AtomicBool>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// How long the server has been silent, as far as this thread can tell.
struct Silence {
    since: Instant,
    last_tick: Instant,
}

impl Silence {
    /// A thread that did not run for this long was not listening either: the headset slept.
    const ASLEEP: Duration = Duration::from_secs(1);

    fn new(now: Instant) -> Self {
        Self { since: now, last_tick: now }
    }

    fn tick(&mut self, now: Instant, last_heard: Option<Instant>) -> Duration {
        if now - self.last_tick >= Self::ASLEEP {
            self.since = now;
        }
        self.last_tick = now;
        self.since = last_heard.map_or(self.since, |t| t.max(self.since));
        now.saturating_duration_since(self.since)
    }
}

impl Client {
    pub fn connect(server: SocketAddr) -> std::io::Result<Self> {
        let bind: SocketAddr = if server.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        }
        .parse()
        .unwrap();
        let sock = openlink_protocol::net::bind_udp(bind)?;
        sock.connect(server)?;
        openlink_protocol::net::set_recv_buffer(&sock, 4 << 20);
        let state = Arc::new(Mutex::new(ClientState::default()));
        let (tx, haptics) = mpsc::channel();
        let (video_tx, video) = mpsc::sync_channel(VIDEO_QUEUE);
        let speakers = Arc::new(Mutex::new(JitterBuffer::new(audio::SPEAKER_CHANNELS, SPEAKER_MARGIN_MS)));
        let rx_speakers = speakers.clone();

        let rx_sock = sock.clone_socket()?;
        rx_sock.set_read_timeout(Some(RX_POLL))?;
        let closed = Arc::new(AtomicBool::new(false));
        let rx_closed = closed.clone();
        let rx_state = state.clone();
        let video_loss_ppm = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let rx_loss = video_loss_ppm.clone();
        std::thread::Builder::new()
            .name("openlink-rx".into())
            .spawn(move || {
                let mut buf = [0u8; 2048];
                let mut reassembler = video::Reassembler::default();
                let mut rng = 0x9e37_79b9u32;
                loop {
                    let n = match rx_sock.recv(&mut buf) {
                        Ok(n) => n,
                        Err(e) => {
                            use std::io::ErrorKind::{ConnectionRefused, TimedOut, WouldBlock};
                            if rx_closed.load(Ordering::Acquire) {
                                return;
                            }
                            // Refused: nothing listens there yet (ICMP port unreachable). Other
                            // errors are the network going away for a moment.
                            if !matches!(e.kind(), ConnectionRefused | TimedOut | WouldBlock) {
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            continue;
                        }
                    };
                    if video::is_video(&buf[..n]) {
                        let loss = rx_loss.load(std::sync::atomic::Ordering::Relaxed);
                        if loss > 0 {
                            rng ^= rng << 13;
                            rng ^= rng >> 17;
                            rng ^= rng << 5;
                            if rng % 1_000_000 < loss {
                                continue;
                            }
                        }
                        on_video(&rx_sock, &mut reassembler, &buf[..n], &video_tx, &rx_state);
                        continue;
                    }
                    if let Some(p) = audio::parse(&buf[..n]) {
                        if p.stream == audio::Stream::Speakers {
                            rx_speakers.lock().unwrap().push(p.seq, p.pcm);
                        }
                        continue;
                    }
                    let t1 = monotonic_ns();
                    match proto::decode::<ServerMessage>(&buf[..n]) {
                        Ok(ServerMessage::ClockPing { t0 }) => {
                            // Answered first: the reply's timing is what clock sync measures.
                            let pong = HeadsetMessage::ClockPong {
                                t0,
                                t1,
                                t2: monotonic_ns(),
                            };
                            let _ = rx_sock.send(&proto::encode(&pong));
                            rx_state.lock().unwrap().last_heard = Some(Instant::now());
                        }
                        Ok(ServerMessage::Welcome(cfg)) => {
                            let mut st = rx_state.lock().unwrap();
                            if st.welcome.is_none() {
                                log::info!("server accepted us: {cfg:?}");
                                // A new session: its video and audio start over.
                                reassembler.restart();
                                rx_speakers.lock().unwrap().reset();
                            }
                            st.welcome = Some(cfg);
                            st.last_heard = Some(Instant::now());
                        }
                        Ok(ServerMessage::Haptics(p)) => {
                            let _ = tx.send(p);
                        }
                        Ok(ServerMessage::LogCapture { active }) => {
                            let mut st = rx_state.lock().unwrap();
                            if active != st.log_capture.is_some() {
                                log::info!("desktop app {} gathering logs", if active { "started" } else { "stopped" });
                            }
                            st.log_capture = active.then(Instant::now);
                        }
                        Ok(ServerMessage::Disconnect) => {
                            log::info!("server closed the session");
                            let mut st = rx_state.lock().unwrap();
                            st.welcome = None;
                            st.log_capture = None;
                        }
                        Err(e) => log::debug!("bad datagram: {e}"),
                    }
                }
            })?;

        Ok(Self {
            sock,
            server,
            state,
            haptics,
            video: Some(video),
            speakers,
            video_loss_ppm,
            give_up_after: None,
            closed,
        })
    }

    /// Has [`Client::run`] return once the server was silent for `after`, rather than wait for it
    /// forever: it may be reachable in another way by then.
    pub fn give_up_after(&mut self, after: Duration) {
        self.give_up_after = Some(after);
    }

    /// Testing: throws away this share of the video datagrams as they arrive, as a lossy
    /// network would (`mock-headset --video-loss`), to exercise error correction and adaptive
    /// bitrate without one.
    pub fn simulate_video_loss(&self, percent: f32) {
        let ppm = (percent.clamp(0.0, 100.0) * 10_000.0) as u32;
        self.video_loss_ppm.store(ppm, std::sync::atomic::Ordering::Relaxed);
    }

    /// Game audio from the PC ([`audio::SPEAKER_CHANNELS`] interleaved, [`audio::SAMPLE_RATE`]),
    /// for the audio output callback to [`JitterBuffer::pop`] from. Plays silence until the
    /// server sends some; only sent when [`StreamConfig::speakers`] is set.
    pub fn speakers(&self) -> Arc<Mutex<JitterBuffer>> {
        self.speakers.clone()
    }

    /// For the audio input callback: sends the microphone to the PC. Only wanted when
    /// [`StreamConfig::microphone`] is set.
    pub fn microphone(&self) -> std::io::Result<MicSender> {
        Ok(MicSender { sock: self.sock.clone_socket()?, packetizer: Packetizer::new(audio::Stream::Microphone) })
    }

    /// Complete, decodable video frames (starting at an IDR), oldest first. Can be taken once.
    pub fn video_frames(&mut self) -> Option<Receiver<video::Frame>> {
        self.video.take()
    }

    /// Sends the headset's own log to the desktop app while it gathers logs
    /// ([`ClientState::log_capture_requested`]).
    pub fn log_sender(&self) -> std::io::Result<LogSender> {
        Ok(LogSender { sock: self.sock.clone_socket()?, seq: 0 })
    }

    /// For the render thread: reports when frames reach the display.
    pub fn frame_reporter(&self) -> std::io::Result<FrameReporter> {
        Ok(FrameReporter { sock: self.sock.clone_socket()? })
    }

    /// Live session state (welcome, video statistics), shared with the receive thread.
    pub fn state(&self) -> Arc<Mutex<ClientState>> {
        self.state.clone()
    }

    pub fn server(&self) -> SocketAddr {
        self.server
    }

    /// Run until `stop` is set (or the server is given up, [`Client::give_up_after`]): say Hello
    /// until welcomed, then stream tracking at `rate_hz`.
    pub fn run(&mut self, source: &mut impl TrackingSource, rate_hz: f64, stop: &AtomicBool) {
        let period = Duration::from_secs_f64(1.0 / rate_hz);
        let mut next = Instant::now();
        let mut last_hello: Option<Instant> = None;
        let mut seq = 0u32;
        let mut last_status: Option<Instant> = None;
        let mut last_stats: Option<Instant> = None;
        let mut last_play_area: Option<PlayArea> = None;
        let mut silence = Silence::new(next);

        while !stop.load(Ordering::Acquire) {
            let (welcomed, last_heard) = {
                let st = self.state.lock().unwrap();
                (st.welcome.is_some(), st.last_heard)
            };
            let silent = silence.tick(Instant::now(), last_heard);
            if self.give_up_after.is_some_and(|after| silent >= after) {
                log::info!("nothing from the server for {} s; giving it up", silent.as_secs());
                break;
            }
            if !welcomed && last_hello.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                let _ = self
                    .sock
                    .send(&proto::encode(&HeadsetMessage::Hello(source.info())));
                last_hello = Some(Instant::now());
            }
            if welcomed {
                let sample = source.sample(monotonic_ns());
                let _ = self
                    .sock
                    .send(&proto::encode(&HeadsetMessage::Tracking { seq, sample }));
                seq = seq.wrapping_add(1);
                let status_due = last_status.is_none_or(|t| t.elapsed() >= STATUS_PERIOD);
                // A recentre moves the boundary in tracking space: send that straight away.
                let play_area = source.play_area();
                if let Some(a) = play_area.filter(|_| status_due || play_area != last_play_area) {
                    let _ = self.sock.send(&proto::encode(&HeadsetMessage::PlayArea(a)));
                }
                last_play_area = play_area;
                if status_due {
                    last_status = Some(Instant::now());
                    if let Some(b) = source.battery() {
                        let _ = self.sock.send(&proto::encode(&HeadsetMessage::Battery(b)));
                    }
                    if let Some(c) = source.controllers() {
                        let _ = self.sock.send(&proto::encode(&HeadsetMessage::Controllers(c)));
                    }
                }
                if last_stats.is_none_or(|t| t.elapsed() >= STATS_PERIOD) {
                    last_stats = Some(Instant::now());
                    let st = self.state.lock().unwrap();
                    let stats = HeadsetVideoStats {
                        frames: st.video.frames,
                        lost_frames: st.video.lost_frames,
                        dropped_frames: st.video.dropped_frames,
                        decoder_overflows: st.video_overflow,
                        shards: st.video.shards,
                        shards_lost: st.video.shards_lost,
                        recovered_frames: st.video.recovered_frames,
                    };
                    drop(st);
                    let _ = self.sock.send(&proto::encode(&HeadsetMessage::VideoStats(stats)));
                }
            } else {
                last_status = None; // report straight away once welcomed (again)
                last_stats = None;
            }
            while let Ok(p) = self.haptics.try_recv() {
                source.haptics(p);
            }

            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                next = now; // fell behind; do not try to catch up with a burst
            }
        }
        let _ = self.sock.send(&proto::encode(&HeadsetMessage::Disconnect));
    }
}

fn on_video(
    sock: &UdpSocket,
    reassembler: &mut video::Reassembler,
    datagram: &[u8],
    frames: &SyncSender<video::Frame>,
    state: &Mutex<ClientState>,
) {
    let result = reassembler.push(datagram);
    match result {
        Ok(frame) => match frames.try_send(frame) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(f)) => {
                // The next frame would reference this one: recover with an IDR.
                state.lock().unwrap().video_overflow += 1;
                reassembler.require_idr();
                let _ = sock.send(&proto::encode(&HeadsetMessage::VideoLoss { frame: f.number }));
            }
        },
        Err(video::Event::Loss { frame }) => {
            let _ = sock.send(&proto::encode(&HeadsetMessage::VideoLoss { frame }));
        }
        Err(video::Event::Pending) => {}
    }
    // Published on every datagram: drops while waiting for an IDR must be visible too.
    state.lock().unwrap().video = reassembler.stats;
}

/// A server that answered a discovery.
#[derive(Debug, Clone)]
pub struct Found {
    pub addr: SocketAddr,
    pub config: StreamConfig,
}

/// Finds a server on the LAN: broadcasts `Hello` until one answers with `Welcome`, for up to
/// `timeout`. The server then simply sees the real client's `Hello` as a reconnect.
pub fn discover(info: &HeadsetInfo, timeout: Duration) -> std::io::Result<Option<Found>> {
    discover_at(info, SocketAddr::from(([255, 255, 255, 255], proto::SERVER_PORT)), timeout)
}

/// Finds a server on a USB network link (NCM), which is IPv6 link-local only: `Hello` goes to
/// the all-nodes multicast address on the interface `scope_id`. The server's USB service relays
/// it (`server/src/usb.rs`) and answers from the PC's own link-local address.
pub fn discover_usb(info: &HeadsetInfo, scope_id: u32, timeout: Duration) -> std::io::Result<Option<Found>> {
    let all_nodes = std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    discover_at(info, std::net::SocketAddrV6::new(all_nodes, proto::SERVER_PORT, 0, scope_id).into(), timeout)
}

/// Sends `Hello` to `target` (a broadcast or multicast address) until a server answers.
fn discover_at(info: &HeadsetInfo, target: SocketAddr, timeout: Duration) -> std::io::Result<Option<Found>> {
    let sock = if target.is_ipv4() {
        let sock = openlink_protocol::net::bind_udp("0.0.0.0:0")?;
        sock.set_broadcast(true)?;
        sock
    } else {
        openlink_protocol::net::bind_udp("[::]:0")?
    };
    sock.set_read_timeout(Some(Duration::from_millis(250)))?;
    let hello = proto::encode(&HeadsetMessage::Hello(info.clone()));
    let start = Instant::now();
    let mut buf = [0u8; 2048];
    while start.elapsed() < timeout {
        sock.send_to(&hello, target)?;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    if let Ok(ServerMessage::Welcome(config)) = proto::decode::<ServerMessage>(&buf[..n]) {
                        let _ = sock.send_to(&proto::encode(&HeadsetMessage::Disconnect), from);
                        return Ok(Some(Found { addr: from, config }));
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(None)
}

/// The headset end of a USB cable connection ([`openlink_protocol::usb`]): a loopback UDP
/// address to give [`Client::connect`] as the server, relayed over the `adb reverse` port.
/// Closed when dropped.
pub struct UsbTunnel {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Drop for UsbTunnel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl UsbTunnel {
    /// Opens the tunnel if the PC end answers on `tunnel` (loopback [`openlink_protocol::usb::TUNNEL_PORT`] on a
    /// headset) within `timeout`; `Ok(None)` if it does not (no cable, adb not forwarding, or
    /// the server does not take ADB). The relay then lives as long as this value and reconnects
    /// on its own when the cable or the server comes back, so the client never notices: the
    /// server simply sees a new address and has it say Hello again.
    pub fn open(tunnel: SocketAddr, timeout: Duration) -> std::io::Result<Option<Self>> {
        use openlink_protocol::usb;
        let Ok(tcp) = usb::connect(tunnel, timeout) else {
            return Ok(None);
        };
        let udp = openlink_protocol::net::bind_udp((std::net::Ipv4Addr::LOCALHOST, 0))?;
        openlink_protocol::net::set_recv_buffer(&udp, 1 << 20);
        // So that `stop` is seen without a client.
        udp.set_read_timeout(Some(Duration::from_millis(100)))?;
        let addr = udp.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new().name("openlink-usb".into()).spawn(move || {
            // The client speaks first (Hello); its address is where the PC's datagrams go.
            // Peeked, so the relay forwards it. (A full-size buffer: Windows fails a peek
            // into a smaller one.)
            let mut peek = vec![0u8; 65536];
            loop {
                if stopped.load(Ordering::Acquire) {
                    return;
                }
                if let Ok((_, from)) = udp.peek_from(&mut peek) {
                    if udp.connect(from).is_ok() {
                        break;
                    }
                }
            }
            let mut tcp = Some(tcp);
            while !stopped.load(Ordering::Acquire) {
                if let Some(tcp) = tcp.take() {
                    log::info!("USB: tunnel up");
                    match usb::pump(tcp, &udp, &stopped) {
                        Ok(()) if stopped.load(Ordering::Acquire) => {
                            log::info!("USB: tunnel closed");
                            return;
                        }
                        Ok(()) => log::info!("USB: tunnel closed; reconnecting"),
                        Err(e) => log::info!("USB: tunnel failed ({e}); reconnecting"),
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
                tcp = usb::connect(tunnel, Duration::from_secs(1)).ok();
            }
        })?;
        Ok(Some(Self { addr, stop }))
    }

    /// Where the client sends to reach the server.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

/// Tells the server when video frames actually reach the display, so it can measure the
/// present-to-photon latency SteamVR should predict across.
pub struct FrameReporter {
    sock: UdpSocket,
}

impl FrameReporter {
    /// Asks for SteamVR's vsync to move by `shift_ns` (+ = later).
    pub fn vsync_shift(&self, shift_ns: i64) {
        let _ = self.sock.send(&proto::encode(&HeadsetMessage::VsyncShift { shift_ns }));
    }

    /// The display's measured frame period, headset clock.
    pub fn display_period(&self, period_ns: i64) {
        let _ = self.sock.send(&proto::encode(&HeadsetMessage::DisplayPeriod { period_ns }));
    }

    /// `present_ns` from the frame's info; the rest on this device's monotonic clock.
    pub fn displayed(&self, present_ns: i64, received_ns: i64, queued_ns: i64, decoded_ns: i64, display_ns: i64) {
        let msg = HeadsetMessage::FrameDisplayed { present_ns, received_ns, queued_ns, decoded_ns, display_ns };
        let _ = self.sock.send(&proto::encode(&msg));
    }
}

/// Sends microphone audio ([`audio::MIC_CHANNELS`] interleaved, [`audio::SAMPLE_RATE`]).
/// See [`Client::log_sender`].
pub struct LogSender {
    sock: UdpSocket,
    seq: u32,
}

impl LogSender {
    /// Sends `text` (whole lines) in as many datagrams as it takes. Returns how many it sent,
    /// so a caller with a backlog can pace itself.
    pub fn send(&mut self, stream: proto::LogStream, text: &str) -> usize {
        let mut sent = 0;
        for chunk in log_chunks(text, proto::MAX_LOG_TEXT) {
            let msg = HeadsetMessage::Log { stream, seq: self.seq, text: chunk.to_owned() };
            self.seq = self.seq.wrapping_add(1);
            let _ = self.sock.send(&proto::encode(&msg));
            sent += 1;
        }
        sent
    }
}

/// Splits `text` into pieces of at most `max` bytes, at line ends where it can and never
/// inside a character.
fn log_chunks(mut text: &str, max: usize) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if text.is_empty() {
            return None;
        }
        let mut end = text.len().min(max);
        if end < text.len() {
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            if let Some(nl) = text[..end].rfind('\n') {
                end = nl + 1;
            }
        }
        let (chunk, rest) = text.split_at(end);
        text = rest;
        Some(chunk)
    })
}

pub struct MicSender {
    sock: UdpSocket,
    packetizer: Packetizer,
}

impl MicSender {
    pub fn send(&mut self, samples: impl IntoIterator<Item = i16>) {
        let sock = &self.sock;
        self.packetizer.push(samples, |d| {
            let _ = sock.send(d);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_counts_from_the_last_sign_of_the_server() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut s = Silence::new(start);
        let mut silent = Duration::ZERO;
        for ms in (0..=5_000).step_by(2) {
            silent = s.tick(at(ms), None);
        }
        assert_eq!(silent, Duration::from_secs(5), "never heard at all");
        assert_eq!(s.tick(at(5_002), Some(at(4_902))), Duration::from_millis(100));
        assert_eq!(s.tick(at(5_102), Some(at(4_902))), Duration::from_millis(200));
        // The headset slept for a minute: that says nothing about the server.
        assert_eq!(s.tick(at(65_000), Some(at(4_902))), Duration::ZERO);
        assert_eq!(s.tick(at(65_500), Some(at(4_902))), Duration::from_millis(500));
    }

    struct Still;

    impl TrackingSource for Still {
        fn info(&self) -> HeadsetInfo {
            HeadsetInfo {
                model: "test".into(),
                serial: "test".into(),
                eye_width: 100,
                eye_height: 100,
                refresh_rates: vec![90.0],
                current_refresh_rate: 90.0,
                ipd_m: 0.063,
                fov: [proto::Fov { angle_left: -0.8, angle_right: 0.8, angle_up: 0.8, angle_down: -0.8 }; 2],
                decoders: vec![proto::Codec::H265],
            }
        }
        fn sample(&mut self, time_ns: i64) -> TrackingSample {
            let hmd = proto::Motion {
                pose: proto::Pose::IDENTITY,
                linear_velocity: [0.0; 3],
                angular_velocity: [0.0; 3],
                flags: Default::default(),
            };
            TrackingSample { sample_time_ns: time_ns, hmd, controllers: [None; 2] }
        }
    }

    /// The server goes away: the client is given up after the time asked for, not before, and
    /// what hangs on it ends too.
    #[test]
    fn a_vanished_server_is_given_up() {
        let server = proto::net::bind_udp("127.0.0.1:0").unwrap();
        let mut client = Client::connect(server.local_addr().unwrap()).unwrap();
        client.give_up_after(Duration::from_millis(600));
        let frames = client.video_frames().unwrap();
        let pings = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let (_, from) = server.recv_from(&mut buf).unwrap();
            for _ in 0..5 {
                std::thread::sleep(Duration::from_millis(100));
                server.send_to(&proto::encode(&ServerMessage::ClockPing { t0: 1 }), from).unwrap();
            }
            Instant::now()
        });
        client.run(&mut Still, 500.0, &AtomicBool::new(false));
        let silent = pings.join().unwrap().elapsed();
        assert!(silent >= Duration::from_millis(550), "given up after {silent:?}");
        assert!(silent < Duration::from_secs(3), "given up only after {silent:?}");
        drop(client);
        assert!(frames.recv_timeout(Duration::from_secs(5)).is_err_and(|e| e == mpsc::RecvTimeoutError::Disconnected));
    }

    #[test]
    fn log_chunks_split_at_lines_and_characters() {
        let text = "aaaa\nbbbb\ncccc\n";
        assert_eq!(log_chunks(text, 11).collect::<Vec<_>>(), ["aaaa\nbbbb\n", "cccc\n"]);
        // A line longer than a chunk is cut, but never inside a character.
        let long = "éééé";
        let chunks: Vec<_> = log_chunks(long, 3).collect();
        assert_eq!(chunks.concat(), long);
        assert!(chunks.iter().all(|c| c.len() <= 3));
        assert_eq!(log_chunks("", 10).count(), 0);
    }
}
