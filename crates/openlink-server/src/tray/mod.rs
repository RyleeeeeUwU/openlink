//! Running in the background: closing the window leaves OpenLink in the system tray, so a
//! headset can connect, and go on streaming, without a window in the way. The tray icon opens
//! the window again and is where OpenLink is quit.
//!
//! * **Windows**: a notification area icon ([`windows`]).
//! * **Linux**: a StatusNotifierItem ([`linux`]), which KDE Plasma shows out of the box and GNOME
//!   with the AppIndicator extension (part of Ubuntu's desktop).
//!
//! On a desktop without a tray, closing the window quits OpenLink: otherwise nothing on the
//! screen would say that it still runs, or let the user end it.
//!
//! Starting OpenLink while it runs in the background brings up the running one's window
//! ([`show_running`]), as its shortcut is where people look for a program that is gone from the
//! screen. The two talk over a loopback port of their own.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use windows as platform;

use eframe::egui::{self, ViewportCommand, ViewportId};
use eframe::UserEvent;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use winit::event_loop::EventLoopProxy;

/// The tray menu's entries.
const OPEN: &str = "Open OpenLink";
const QUIT: &str = "Quit OpenLink";

/// Loopback UDP: where a running OpenLink hears that another one was started.
const INSTANCE_PORT: u16 = 9761;
const SHOW: &[u8] = b"OpenLink: show the window";
const SHOWN: &[u8] = b"OpenLink: shown";

/// What the tray (or another start of OpenLink) asks of the window, from any thread.
pub struct Control {
    state: Mutex<State>,
    /// Wakes the main thread's event loop, whether or not it shows a window.
    wake: Mutex<EventLoopProxy<UserEvent>>,
}

#[derive(Default)]
struct State {
    /// The open window, if there is one.
    window: Option<egui::Context>,
    /// A window is wanted while there is none.
    open: bool,
    quit: bool,
}

impl Control {
    pub fn new(wake: EventLoopProxy<UserEvent>) -> Arc<Self> {
        Arc::new(Self { state: Mutex::default(), wake: Mutex::new(wake) })
    }

    /// Opens the window, or brings the open one to the front.
    pub fn open(&self) {
        let window = {
            let mut s = self.state.lock().unwrap();
            s.open = s.window.is_none();
            s.window.clone()
        };
        if let Some(window) = window {
            window.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Minimized(false));
            window.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Focus);
        }
        self.wake();
    }

    /// Ends OpenLink, as closing the window did before there was a tray.
    pub fn quit(&self) {
        let window = {
            let mut s = self.state.lock().unwrap();
            s.quit = true;
            s.window.clone()
        };
        if let Some(window) = window {
            window.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
        }
        self.wake();
    }

    fn wake(&self) {
        // The event itself means nothing: the loop looks at the state whenever it wakes.
        let event = UserEvent::RequestRepaint {
            viewport_id: ViewportId::ROOT,
            when: Instant::now(),
            cumulative_pass_nr: 0,
        };
        let _ = self.wake.lock().unwrap().send_event(event);
    }

    /// The window is there (`Some`) or gone.
    pub fn set_window(&self, window: Option<egui::Context>) {
        let mut s = self.state.lock().unwrap();
        s.open = false;
        // Quit while it was being opened.
        if let (true, Some(window)) = (s.quit, &window) {
            window.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
        }
        s.window = window;
    }

    pub fn quitting(&self) -> bool {
        self.state.lock().unwrap().quit
    }

    /// Whether waiting without a window is over: one is wanted, or OpenLink is to end.
    pub fn wanted(&self) -> bool {
        let s = self.state.lock().unwrap();
        s.open || s.quit
    }
}

/// The tray icon, there until this is dropped.
pub struct Tray(platform::Icon);

impl Tray {
    /// `None` if there cannot be one.
    pub fn start(control: &Arc<Control>) -> Option<Self> {
        match platform::Icon::new(control.clone()) {
            Ok(icon) => Some(Self(icon)),
            Err(e) => {
                log::warn!("no tray icon, so closing the window quits OpenLink: {e}");
                None
            }
        }
    }

    /// Whether the desktop shows the icon right now.
    pub fn shown(&self) -> bool {
        self.0.shown()
    }
}

/// Brings up the window when OpenLink is started again (see [`show_running`]).
pub fn listen(control: &Arc<Control>) {
    let control = control.clone();
    let started = openlink_protocol::net::bind_udp((Ipv4Addr::LOCALHOST, INSTANCE_PORT)).and_then(|sock| {
        std::thread::Builder::new().name("instance".into()).spawn(move || answer(&sock, || control.open()))
    });
    if let Err(e) = started {
        log::warn!("starting OpenLink again will not bring up this window (UDP {INSTANCE_PORT}: {e})");
    }
}

fn answer(sock: &UdpSocket, show: impl Fn()) {
    let mut buf = [0u8; 64];
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) if &buf[..n] == SHOW => {
                show();
                let _ = sock.send_to(SHOWN, from);
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Has an OpenLink that already runs show its window. `false` if none answers: then this is the
/// only one, or the other has no window to show (`--headless`, or a version before the tray).
pub fn show_running() -> bool {
    // Windows only lets a program come to the front if the one the user just started allows it.
    #[cfg(windows)]
    platform::allow_foreground();
    ask(INSTANCE_PORT).unwrap_or(false)
}

fn ask(port: u16) -> std::io::Result<bool> {
    // Not `bind_udp`: here the refusal that it hides is welcome, as it says at once that nobody
    // listens, instead of after the timeout.
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    sock.connect((Ipv4Addr::LOCALHOST, port))?;
    sock.set_read_timeout(Some(Duration::from_secs(1)))?;
    sock.send(SHOW)?;
    let mut buf = [0u8; 64];
    let n = sock.recv(&mut buf)?;
    Ok(&buf[..n] == SHOWN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_start_reaches_the_first() {
        let sock = openlink_protocol::net::bind_udp((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = sock.local_addr().unwrap().port();
        let (tx, shown) = mpsc::channel();
        std::thread::spawn(move || answer(&sock, move || tx.send(()).unwrap()));
        assert!(ask(port).unwrap());
        shown.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn the_first_start_hears_quickly_that_it_is_alone() {
        let port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let start = Instant::now();
        assert!(!ask(port).unwrap_or(false));
        assert!(start.elapsed() < Duration::from_millis(900), "{:?}", start.elapsed());
    }
}
