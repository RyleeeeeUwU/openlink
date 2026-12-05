//! The headset link over a USB cable: the same UDP datagrams, carried over a TCP connection that
//! `adb reverse` forwards from the headset to the PC.
//!
//! ADB is the only USB path to a Quest that needs neither root nor tethering, and it forwards
//! TCP only. So each end runs a relay between a local UDP socket and the TCP connection, and the
//! session code on both sides keeps talking UDP as over Wi-Fi: the headset's client sends to its
//! relay on its own loopback, and the server sees the PC relay as a headset at a loopback
//! address. A cable does not lose packets, so TCP's head-of-line blocking costs nothing here,
//! while the relays add only a loopback hop on each side.
//!
//! The PC end listens on loopback TCP [`TUNNEL_PORT`] and greets each connection with
//! [`GREETING`]: adbd accepts a connection on the headset even when nothing listens on the PC
//! (and closes it straight after), so a headset only counts the tunnel as up once the greeting
//! arrives. Each datagram is then framed as `[length: u16 LE][datagram]`, both ways.

use std::io::{self, BufReader, Read, Write};
use crate::net::CloneSocket;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Loopback TCP port the PC end listens on, and the headset port `adb reverse` forwards to it.
/// Shares its number with the UDP [`crate::SERVER_PORT`]; TCP and UDP ports are separate.
pub const TUNNEL_PORT: u16 = crate::SERVER_PORT;

/// The PC end's first bytes on every connection. The last byte is the tunnel's version, bumped
/// if the framing ever changes (the datagrams inside carry their own `PROTOCOL_VERSION`).
pub const GREETING: [u8; 8] = *b"OLUSB\0\0\x01";

/// How much the UDP-to-TCP direction gathers into one write. A video frame arrives as a burst of
/// a few hundred datagrams; one write per datagram would make one adb packet each.
const BATCH: usize = 256 << 10;

/// How often a relay blocked on a read looks whether it should stop.
const POLL: Duration = Duration::from_millis(100);

/// Appends `datagram` to `out`, framed.
pub fn frame(out: &mut Vec<u8>, datagram: &[u8]) {
    let len = u16::try_from(datagram.len()).expect("a datagram fits in 64 KiB");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(datagram);
}

/// Reads the next framed datagram into `buf`, returning its length. EOF is an error.
pub fn read_frame(r: &mut impl Read, buf: &mut [u8; 65536]) -> io::Result<usize> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len)?;
    let len = u16::from_le_bytes(len) as usize;
    r.read_exact(&mut buf[..len])?;
    Ok(len)
}

/// PC end: greets a freshly accepted connection.
pub fn greet(tcp: &mut TcpStream) -> io::Result<()> {
    tcp.set_nodelay(true)?;
    tcp.write_all(&GREETING)
}

/// Headset end: connects to the PC end through `addr` (the `adb reverse` port on loopback) and
/// waits for its greeting. Fails if nothing answers within `timeout`.
pub fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let mut tcp = TcpStream::connect_timeout(&addr, timeout)?;
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(timeout))?;
    let mut greeting = [0u8; GREETING.len()];
    tcp.read_exact(&mut greeting)?;
    if greeting != GREETING {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not an OpenLink USB tunnel"));
    }
    tcp.set_read_timeout(None)?;
    Ok(tcp)
}

/// Relays between `tcp` and the connected `udp` socket until the TCP connection ends or `stop`
/// is set. `udp`'s read timeout is changed.
pub fn pump(tcp: TcpStream, udp: &UdpSocket, stop: &AtomicBool) -> io::Result<()> {
    let done = Arc::new(AtomicBool::new(false));
    let rx = {
        let (mut tcp, udp, done) = (BufReader::with_capacity(BATCH, tcp.clone_socket()?), udp.clone_socket()?, done.clone());
        std::thread::Builder::new().name("usb-rx".into()).spawn(move || {
            let mut buf = Box::new([0u8; 65536]);
            while let Ok(n) = read_frame(&mut tcp, &mut buf) {
                // Refused (the peer is not running yet) is the same as a datagram lost on the way.
                let _ = udp.send(&buf[..n]);
            }
            done.store(true, Ordering::Release);
        })?
    };

    udp.set_read_timeout(Some(POLL))?;
    let mut tcp_tx = &tcp;
    let mut buf = [0u8; 65536];
    let mut out = Vec::with_capacity(BATCH + buf.len());
    let result = loop {
        if stop.load(Ordering::Acquire) || done.load(Ordering::Acquire) {
            break Ok(());
        }
        match udp.recv(&mut buf) {
            Ok(n) => frame(&mut out, &buf[..n]),
            Err(e) if is_retry(&e) => continue,
            Err(e) => break Err(e),
        }
        // Gather whatever else is already queued (the rest of a video frame) into this write.
        udp.set_nonblocking(true)?;
        while out.len() < BATCH {
            match udp.recv(&mut buf) {
                Ok(n) => frame(&mut out, &buf[..n]),
                Err(_) => break,
            }
        }
        udp.set_nonblocking(false)?;
        if let Err(e) = tcp_tx.write_all(&out) {
            break Err(e);
        }
        out.clear();
    };
    let _ = tcp.shutdown(std::net::Shutdown::Both);
    let _ = rx.join();
    result
}

/// A receive that timed out, or reported a refused send (Linux, on a connected socket).
fn is_retry(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::bind_udp;
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn frames_round_trip() {
        let mut out = Vec::new();
        frame(&mut out, b"hello");
        frame(&mut out, b"");
        frame(&mut out, &[7u8; 1400]);
        let mut r = &out[..];
        let mut buf = Box::new([0u8; 65536]);
        let n = read_frame(&mut r, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(read_frame(&mut r, &mut buf).unwrap(), 0);
        let n = read_frame(&mut r, &mut buf).unwrap();
        assert_eq!(&buf[..n], &[7u8; 1400][..]);
        assert!(read_frame(&mut r, &mut buf).is_err());
    }

    #[test]
    fn connect_needs_the_greeting() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        // Accepted and closed without a greeting, as adbd does when the PC end is missing.
        let t = std::thread::spawn(move || drop(listener.accept()));
        assert!(connect(addr, Duration::from_secs(2)).is_err());
        t.join().unwrap();
    }

    /// Two relays back to back, as on the headset and the PC: datagrams keep their boundaries
    /// and order both ways, including a burst like a video frame.
    #[test]
    fn relays_datagrams_both_ways() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tunnel = listener.local_addr().unwrap();
        let local = |s: &UdpSocket| s.local_addr().unwrap();
        let server = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let headset = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let pc_relay = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let hs_relay = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        pc_relay.connect(local(&server)).unwrap();
        hs_relay.connect(local(&headset)).unwrap();
        headset.connect(local(&hs_relay)).unwrap();
        crate::net::set_recv_buffer(&headset, 4 << 20);
        let stop = Arc::new(AtomicBool::new(false));

        let pc = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let (mut tcp, _) = listener.accept().unwrap();
                greet(&mut tcp).unwrap();
                pump(tcp, &pc_relay, &stop)
            })
        };
        let tcp = connect(tunnel, Duration::from_secs(2)).unwrap();
        let hs = {
            let stop = stop.clone();
            std::thread::spawn(move || pump(tcp, &hs_relay, &stop))
        };

        server.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        headset.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 2048];
        headset.send(b"hello").unwrap();
        let (n, pc_side) = server.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
        for i in 0..300u32 {
            let mut d = vec![(i % 251) as u8; 1400];
            d[..4].copy_from_slice(&i.to_le_bytes());
            server.send_to(&d, pc_side).unwrap();
        }
        for i in 0..300u32 {
            let n = headset.recv(&mut buf).unwrap();
            assert_eq!(n, 1400);
            assert_eq!(u32::from_le_bytes(buf[..4].try_into().unwrap()), i);
        }

        stop.store(true, Ordering::Release);
        pc.join().unwrap().unwrap();
        hs.join().unwrap().unwrap();
    }
}
