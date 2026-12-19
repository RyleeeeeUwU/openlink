//! Sockets that behave the same on every platform.

use std::io;
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};

/// `try_clone` for sockets, whose clone child processes do not inherit. Use it instead of
/// `try_clone` everywhere.
///
/// On Windows std's `try_clone` gives an inheritable handle, so every process started while
/// the clone is open gets a copy of the socket. The server starts `adb`, whose server keeps
/// running in the background: it held the server's UDP ports after the server had quit, and the
/// next start failed with "Only one usage of each socket address" (WSAEADDRINUSE) until
/// `adb kill-server`. (Unix clones are close-on-exec already.)
pub trait CloneSocket: Sized {
    fn clone_socket(&self) -> io::Result<Self>;
}

macro_rules! clone_socket {
    ($($t:ty),*) => {$(
        impl CloneSocket for $t {
            fn clone_socket(&self) -> io::Result<Self> {
                let clone = self.try_clone()?;
                #[cfg(windows)]
                {
                    use std::os::windows::io::AsRawSocket;
                    not_inherited(clone.as_raw_socket())?;
                }
                Ok(clone)
            }
        }
    )*};
}
clone_socket!(UdpSocket, TcpStream);

#[cfg(windows)]
fn not_inherited(socket: std::os::windows::io::RawSocket) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
    // SAFETY: a live socket handle owned by the caller.
    if unsafe { SetHandleInformation(socket as usize as _, HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Binds a UDP socket. On Windows it also stops the socket from failing its next receive with
/// `WSAECONNRESET` after a datagram it sent was refused (an ICMP port unreachable): that is how
/// Windows reports sending to a peer that is not running yet, e.g. the server before SteamVR
/// starts, and on Linux an unconnected socket never sees it.
pub fn bind_udp(addr: impl ToSocketAddrs) -> io::Result<UdpSocket> {
    let sock = UdpSocket::bind(addr)?;
    #[cfg(windows)]
    ignore_connection_reset(&sock)?;
    Ok(sock)
}

/// [`bind_udp`] for an IPv6-only socket on `port` of every interface, so it can share the port
/// number with an IPv4 socket bound to `0.0.0.0` (Linux makes `[::]` dual-stack by default,
/// which would collide with it).
pub fn bind_udp_v6_only(port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let sock = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_only_v6(true)?;
    sock.bind(&std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port)).into())?;
    let sock: UdpSocket = sock.into();
    #[cfg(windows)]
    ignore_connection_reset(&sock)?;
    Ok(sock)
}

/// Enlarges a socket's receive buffer, for sockets that take a video frame's burst of a few
/// hundred datagrams at once (the default buffer drops some). Failure is only logged, and so
/// is a smaller buffer than asked for: Linux and Android silently cap it at
/// `net.core.rmem_max`.
pub fn set_recv_buffer(sock: &UdpSocket, bytes: i32) {
    #[cfg(unix)]
    let r = {
        use std::os::fd::AsRawFd;
        // SAFETY: valid socket and option value.
        unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw const bytes).cast(),
                std::mem::size_of::<i32>() as libc::socklen_t,
            )
        }
    };
    #[cfg(windows)]
    let r = {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{setsockopt, SOL_SOCKET, SO_RCVBUF};
        // SAFETY: valid socket and option value.
        unsafe {
            setsockopt(
                sock.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_RCVBUF,
                (&raw const bytes).cast(),
                std::mem::size_of::<i32>() as i32,
            )
        }
    };
    #[cfg(not(any(unix, windows)))]
    let r = 0;
    if r != 0 {
        log::warn!("cannot enlarge the UDP receive buffer: {}", io::Error::last_os_error());
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let (mut got, mut len) = (0i32, std::mem::size_of::<i32>() as libc::socklen_t);
        // SAFETY: valid socket and out pointers.
        let r = unsafe {
            libc::getsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw mut got).cast(), &mut len)
        };
        // Linux reports twice what it was given, for its own bookkeeping.
        if r == 0 && got / 2 < bytes {
            log::warn!("UDP receive buffer is {} KB, not the {} KB asked for", got / 2048, bytes / 1024);
        }
    }
}

#[cfg(windows)]
fn ignore_connection_reset(sock: &UdpSocket) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{WSAGetLastError, WSAIoctl};
    /// `_WSAIOW(IOC_VENDOR, 12)`.
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    let off: u32 = 0;
    let mut returned = 0u32;
    // SAFETY: a live socket; the input buffer is a BOOL and there is no output buffer.
    let r = unsafe {
        WSAIoctl(
            sock.as_raw_socket() as usize,
            SIO_UDP_CONNRESET,
            (&raw const off).cast(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if r != 0 {
        // SAFETY: plain call.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    #[cfg(windows)]
    #[test]
    fn clones_are_not_inherited() {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};
        let inherited = |s: &UdpSocket| {
            let mut flags = 0u32;
            // SAFETY: a live socket handle and a valid out pointer.
            assert_ne!(unsafe { GetHandleInformation(s.as_raw_socket() as usize as _, &mut flags) }, 0);
            flags & HANDLE_FLAG_INHERIT != 0
        };
        let a = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(!inherited(&a.clone_socket().unwrap()));
    }

    #[test]
    fn a_refused_datagram_does_not_fail_the_next_receive() {
        let a = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // A port nobody listens on (bound, then closed).
        let closed = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        a.send_to(b"x", closed).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let b = bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        b.send_to(b"y", a.local_addr().unwrap()).unwrap();
        a.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut buf = [0u8; 4];
        let (n, _) = a.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"y");
    }
}
