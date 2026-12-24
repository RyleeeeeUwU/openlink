//! USB cable mode: the PC end of both ways a headset can stream over its cable.
//!
//! * **USB network link (NCM)**, no developer mode needed: the headset app asks Horizon OS for the
//!   cable as a network link (`openlink-quest/src/usb_net.rs`), which the PC sees as an ordinary
//!   network adapter. The link is IPv6 link-local only, so this service listens on IPv6 UDP
//!   [`SERVER_PORT`] (the session's own socket is IPv4) and relays each link-local peer through
//!   a loopback UDP socket of its own into the session.
//! * **ADB** (developer mode), only with the "ADB fallback" setting ([`Settings::usb_adb`]): this
//!   service keeps `adb reverse` set up on every connected headset (so the app's loopback TCP
//!   [`TUNNEL_PORT`] reaches this PC) and relays each [`openlink_protocol::usb`] tunnel
//!   connection the same way. `adb reverse` lasts until the headset is unplugged or the adb
//!   server restarts, so it is renewed every few seconds while no tunnel is up; the headset app
//!   retries just as often.
//!
//! Either way the session sees a headset at a loopback address and runs exactly as over Wi-Fi;
//! in this mode it ignores headsets anywhere else (see `session.rs`), so the stream never falls
//! back to Wi-Fi without being asked. Both only run while the connection setting is
//! "USB cable". Without the ADB setting `adb` is not even looked for, and nothing listens for
//! its tunnel, so a forwarding left over from before leads nowhere.

use crate::config::{ConnectionMode, Settings};
use crate::session::{Status, UsbLink};
use openlink_protocol::net::CloneSocket;
use openlink_protocol::{net, usb, SERVER_PORT};
use std::io;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const TUNNEL_PORT: u16 = usb::TUNNEL_PORT;
/// How often `adb reverse` is renewed while no headset is connected over the cable.
const ADB_PERIOD: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(100);
/// A USB network peer silent this long is forgotten (the session times a headset out sooner).
const PEER_IDLE: Duration = Duration::from_secs(5);
/// How often new network interfaces (a headset just plugged in) are looked for.
const INTERFACE_POLL: Duration = Duration::from_secs(2);

pub struct UsbService {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl UsbService {
    pub fn start(status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new().name("usb".into()).spawn(move || run(&status, &settings, &stop))?
        };
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for UsbService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// A running relay for one tunnel connection.
struct Tunnel {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Tunnel {
    fn close(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

fn set_status(status: &Mutex<Status>, text: Option<String>) {
    let mut st = status.lock().unwrap();
    if st.usb != text {
        if let Some(t) = &text {
            log::info!("USB: {t}");
        }
        st.usb = text;
    }
}

fn set_link(status: &Mutex<Status>, link: Option<UsbLink>) {
    status.lock().unwrap().usb_link = link;
}

fn run(status: &Mutex<Status>, settings: &Mutex<Settings>, stop: &AtomicBool) {
    let mut listener: Option<TcpListener> = None;
    let mut tunnel: Option<Tunnel> = None;
    let mut ncm: Option<NcmRelay> = None;
    let mut adb: Option<Adb> = None;
    let mut last_adb: Option<Instant> = None;

    while !stop.load(Ordering::Acquire) {
        let (mode, use_adb) = {
            let s = settings.lock().unwrap();
            (s.connection, s.usb_adb)
        };
        if mode != ConnectionMode::Usb || !use_adb {
            // Closing the tunnel ends a session that runs over it.
            listener = None;
            last_adb = None;
            if let Some(t) = tunnel.take() {
                log::info!("USB: ADB is off, closing its tunnel");
                t.close();
            }
        }
        if mode != ConnectionMode::Usb {
            if let Some(r) = ncm.take() {
                log::info!("USB: off");
                r.close();
            }
            set_status(status, None);
            set_link(status, None);
            std::thread::sleep(POLL * 2);
            continue;
        }

        if ncm.is_none() {
            match NcmRelay::start() {
                Ok(r) => ncm = Some(r),
                Err(e) => {
                    let text = format!("cannot listen for USB network links on IPv6 UDP {SERVER_PORT}: {e}");
                    // With ADB on, the cable may still work; its status lines follow.
                    if use_adb {
                        log::warn!("USB: {text}");
                    } else {
                        set_status(status, Some(text));
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                }
            }
        }
        let ncm_peer = ncm.as_ref().and_then(|r| *r.active.lock().unwrap());

        if !use_adb {
            set_link(status, ncm_peer.map(|_| UsbLink::NetworkLink));
            set_status(
                status,
                Some(match ncm_peer {
                    Some(peer) => format!("headset connected over the USB network link ({})", peer.ip()),
                    None => "waiting for the headset's USB network link".into(),
                }),
            );
            std::thread::sleep(POLL);
            continue;
        }

        if listener.is_none() {
            match TcpListener::bind((Ipv4Addr::LOCALHOST, TUNNEL_PORT)).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
                Ok(l) => listener = Some(l),
                Err(e) => {
                    set_status(status, Some(format!("cannot listen on TCP {TUNNEL_PORT}: {e}")));
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            }
        }
        if tunnel.as_ref().is_some_and(|t| t.thread.is_finished()) {
            log::info!("USB: tunnel closed");
            tunnel.take().unwrap().close();
        }

        set_link(
            status,
            if ncm_peer.is_some() {
                Some(UsbLink::NetworkLink)
            } else if tunnel.is_some() {
                Some(UsbLink::Adb)
            } else {
                None
            },
        );
        if let Some(peer) = ncm_peer {
            set_status(status, Some(format!("headset connected over the USB network link ({})", peer.ip())));
        } else if tunnel.is_none() && last_adb.is_none_or(|t| t.elapsed() >= ADB_PERIOD) {
            last_adb = Some(Instant::now());
            if adb.is_none() {
                adb = Adb::find();
            }
            // Without adb only the USB network link is possible, which needs nothing here.
            let text = match &adb {
                None => "waiting for the headset's USB network link (no ADB fallback: adb was not found)".into(),
                Some(adb) => adb.reverse_all(),
            };
            set_status(status, Some(text));
        }

        match listener.as_ref().unwrap().accept() {
            Ok((tcp, from)) => {
                if let Some(t) = tunnel.take() {
                    log::info!("USB: a new tunnel replaces the previous one");
                    t.close();
                }
                log::info!("USB: tunnel opened from {from}");
                match open_tunnel(tcp) {
                    Ok(t) => {
                        tunnel = Some(t);
                        set_status(status, Some("headset app connected over the cable".into()));
                    }
                    Err(e) => set_status(status, Some(format!("cannot open the tunnel: {e}"))),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(POLL),
            Err(e) => {
                log::warn!("USB: accept: {e}");
                std::thread::sleep(POLL);
            }
        }
    }
    if let Some(t) = tunnel.take() {
        t.close();
    }
    if let Some(r) = ncm.take() {
        r.close();
    }
}

/// Relays headsets on a USB network link (IPv6 link-local) into the session.
struct NcmRelay {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
    /// The peer that sent most recently, for the status line.
    active: Arc<Mutex<Option<SocketAddrV6>>>,
}

impl NcmRelay {
    fn start() -> io::Result<Self> {
        let sock = net::bind_udp_v6_only(SERVER_PORT)?;
        sock.set_read_timeout(Some(POLL))?;
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(Mutex::new(None));
        let thread = {
            let (stop, active) = (stop.clone(), active.clone());
            std::thread::Builder::new().name("usb-ncm".into()).spawn(move || ncm_loop(&sock, &stop, &active))?
        };
        log::info!("USB: listening for USB network links on IPv6 UDP {SERVER_PORT}");
        Ok(Self { stop, thread, active })
    }

    fn close(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

/// One headset on the link: its loopback socket into the session.
struct Peer {
    udp: UdpSocket,
    last: Instant,
    stop: Arc<AtomicBool>,
}

fn ncm_loop(sock: &UdpSocket, stop: &AtomicBool, active: &Mutex<Option<SocketAddrV6>>) {
    let mut peers: HashMap<SocketAddrV6, Peer> = HashMap::new();
    let mut buf = [0u8; 65536];
    let mut joined = std::collections::HashSet::new();
    let mut last_interfaces: Option<Instant> = None;
    while !stop.load(Ordering::Acquire) {
        if last_interfaces.is_none_or(|t| t.elapsed() >= INTERFACE_POLL) {
            last_interfaces = Some(Instant::now());
            join_all_nodes(sock, &mut joined);
        }
        peers.retain(|addr, p| {
            let keep = p.last.elapsed() < PEER_IDLE;
            if !keep {
                log::info!("USB: network link peer {addr} went quiet");
                p.stop.store(true, Ordering::Release);
            }
            keep
        });
        {
            let mut current = active.lock().unwrap();
            if current.is_some_and(|a| !peers.contains_key(&a)) {
                *current = None;
            }
        }

        let (n, from) = match sock.recv_from(&mut buf) {
            Ok((n, SocketAddr::V6(from))) => (n, from),
            Ok(_) => continue,
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(e) => {
                log::warn!("USB: network link socket: {e}");
                std::thread::sleep(POLL);
                continue;
            }
        };
        // The USB link is link-local only; anything else reached us some other way.
        if !from.ip().is_unicast_link_local() {
            continue;
        }
        let peer = match peers.entry(from) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match open_peer(sock, from) {
                Ok(p) => {
                    log::info!("USB: headset on a USB network link at {from}");
                    e.insert(p)
                }
                Err(err) => {
                    log::warn!("USB: cannot relay {from}: {err}");
                    continue;
                }
            },
        };
        peer.last = Instant::now();
        *active.lock().unwrap() = Some(from);
        let _ = peer.udp.send(&buf[..n]);
    }
    for p in peers.values() {
        p.stop.store(true, Ordering::Release);
    }
}

/// The headset finds this PC with `Hello` sent to the IPv6 all-nodes group on the link. Windows
/// only delivers multicast to sockets that joined the group on that interface (Linux delivers
/// all-nodes traffic to any socket on the port), so the group is joined on every interface with
/// IPv6, including the headset's adapter when it appears.
fn join_all_nodes(sock: &UdpSocket, joined: &mut std::collections::HashSet<u32>) {
    const ALL_NODES: std::net::Ipv6Addr = std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);
    let present: std::collections::HashSet<u32> = ipv6_interfaces().into_iter().collect();
    // An interface that went away (a headset unplugged) may come back with the same index.
    joined.retain(|i| present.contains(i));
    for &index in &present {
        if joined.contains(&index) {
            continue;
        }
        match sock.join_multicast_v6(&ALL_NODES, index) {
            Ok(()) => {
                log::debug!("USB: listening for discovery on interface {index}");
                joined.insert(index);
            }
            // Already a member (Linux reports EADDRINUSE).
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                joined.insert(index);
            }
            Err(e) => log::debug!("USB: cannot join ff02::1 on interface {index}: {e}"),
        }
    }
}

/// Indexes of the connected interfaces that run IPv6. (Listing addresses instead would miss
/// the headset's adapter: it has only a link-local one, which address listings tend to skip.)
#[cfg(windows)]
fn ipv6_interfaces() -> Vec<u32> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIpInterfaceTable, MIB_IPINTERFACE_TABLE};
    use windows::Win32::Networking::WinSock::AF_INET6;
    let mut table: *mut MIB_IPINTERFACE_TABLE = std::ptr::null_mut();
    // SAFETY: the table is allocated by the call and freed below.
    if unsafe { GetIpInterfaceTable(AF_INET6, &mut table) }.0 != 0 || table.is_null() {
        return Vec::new();
    }
    // SAFETY: NumEntries rows follow the header.
    let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
    let indexes = rows.iter().filter(|r| r.Connected).map(|r| r.InterfaceIndex).collect();
    // SAFETY: allocated by GetIpInterfaceTable.
    unsafe { FreeMibTable(table.cast()) };
    indexes
}

#[cfg(not(any(target_os = "linux", windows)))]
fn ipv6_interfaces() -> Vec<u32> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn ipv6_interfaces() -> Vec<u32> {
    // SAFETY: the list is terminated by a zero entry and freed below.
    unsafe {
        let list = libc::if_nameindex();
        if list.is_null() {
            return Vec::new();
        }
        let mut indexes = Vec::new();
        let mut entry = list;
        while (*entry).if_index != 0 {
            indexes.push((*entry).if_index);
            entry = entry.add(1);
        }
        libc::if_freenameindex(list);
        indexes
    }
}

/// A loopback socket into the session for the headset at `peer`, with a thread sending what the
/// session answers back out on the link.
fn open_peer(link: &UdpSocket, peer: SocketAddrV6) -> io::Result<Peer> {
    let udp = net::bind_udp((Ipv4Addr::LOCALHOST, 0))?;
    // The session sends each video frame as one burst of datagrams into this socket.
    net::set_recv_buffer(&udp, 8 << 20);
    udp.connect((Ipv4Addr::LOCALHOST, SERVER_PORT))?;
    udp.set_read_timeout(Some(POLL))?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (rx, link, stop) = (udp.clone_socket()?, link.clone_socket()?, stop.clone());
        std::thread::Builder::new().name("usb-ncm-tx".into()).spawn(move || {
            let mut buf = [0u8; 65536];
            while !stop.load(Ordering::Acquire) {
                // A timeout, or the session not running yet, is not an error.
                if let Ok(n) = rx.recv(&mut buf) {
                    let _ = link.send_to(&buf[..n], peer);
                }
            }
        })?;
    }
    Ok(Peer { udp, last: Instant::now(), stop })
}

/// Starts relaying `tcp` into the session's headset socket from a new loopback UDP socket,
/// which the session sees as the headset.
fn open_tunnel(mut tcp: TcpStream) -> io::Result<Tunnel> {
    tcp.set_nonblocking(false)?;
    usb::greet(&mut tcp)?;
    let udp = net::bind_udp((Ipv4Addr::LOCALHOST, 0))?;
    // The session sends each video frame as one burst of datagrams into this socket.
    net::set_recv_buffer(&udp, 8 << 20);
    udp.connect((Ipv4Addr::LOCALHOST, SERVER_PORT))?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new().name("usb-tx".into()).spawn(move || {
            if let Err(e) = usb::pump(tcp, &udp, &stop) {
                log::info!("USB: tunnel ended: {e}");
            }
        })?
    };
    Ok(Tunnel { stop, thread })
}

/// The `adb` executable.
pub(crate) struct Adb(PathBuf);

impl Adb {
    /// `ADB`, then `adb` on PATH, then the platform-tools of the usual SDK locations.
    pub(crate) fn find() -> Option<Self> {
        let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(p) = std::env::var_os("ADB") {
            candidates.push(p.into());
        }
        candidates.push(exe.into());
        for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
            if let Some(sdk) = std::env::var_os(var) {
                candidates.push(PathBuf::from(sdk).join("platform-tools").join(exe));
            }
        }
        #[cfg(windows)]
        if let Some(local) = dirs::data_local_dir() {
            candidates.push(local.join("Android").join("Sdk").join("platform-tools").join(exe));
        }
        #[cfg(not(windows))]
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join("Android").join("Sdk").join("platform-tools").join(exe));
        }
        candidates.into_iter().map(Adb).find(|adb| adb.run(&["version"]).is_ok())
    }

    pub(crate) fn run(&self, args: &[&str]) -> io::Result<String> {
        // A console program started from the windowed app would flash a console window.
        let mut cmd = self.command();
        cmd.args(args);
        let out = cmd.output()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            Ok(text)
        } else {
            Err(io::Error::other(text.trim().to_owned()))
        }
    }

    /// A command running this `adb` (without its window on Windows), for output that should go
    /// somewhere else than a string (`logcapture`).
    pub(crate) fn command(&self) -> Command {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut cmd = Command::new(&self.0);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd
    }

    /// Serial numbers of the devices ready for commands (connected and authorized).
    pub(crate) fn ready_devices(&self) -> io::Result<Vec<String>> {
        let devices = self.run(&["devices"])?;
        Ok(devices
            .lines()
            .skip_while(|l| !l.starts_with("List of devices"))
            .skip(1)
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                match (fields.next(), fields.next()) {
                    (Some(serial), Some("device")) => Some(serial.to_owned()),
                    _ => None,
                }
            })
            .collect())
    }

    /// Forwards [`TUNNEL_PORT`] on every connected device to this PC; returns a status line.
    fn reverse_all(&self) -> String {
        let devices = match self.run(&["devices"]) {
            Ok(text) => text,
            Err(e) => return format!("adb failed: {e}"),
        };
        let mut ready = Vec::new();
        let mut unauthorized = 0;
        for line in devices.lines().skip_while(|l| !l.starts_with("List of devices")).skip(1) {
            let mut fields = line.split_whitespace();
            match (fields.next(), fields.next()) {
                (Some(serial), Some("device")) => ready.push(serial.to_owned()),
                (Some(_), Some("unauthorized")) => unauthorized += 1,
                _ => {}
            }
        }
        if ready.is_empty() {
            return if unauthorized > 0 {
                "headset found but not authorized: put it on and allow USB debugging".into()
            } else {
                "no headset on USB: plug it in (developer mode, USB debugging allowed)".into()
            };
        }
        let port = format!("tcp:{TUNNEL_PORT}");
        let mut errors = Vec::new();
        for serial in &ready {
            if let Err(e) = self.run(&["-s", serial, "reverse", &port, &port]) {
                errors.push(format!("{serial}: {e}"));
            }
        }
        if errors.is_empty() {
            format!("waiting for the OpenLink app (USB network link, or adb on {})", ready.join(", "))
        } else {
            format!("adb reverse failed: {}", errors.join("; "))
        }
    }
}
