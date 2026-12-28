//! Hotspot mode: the PC hosts a Wi-Fi network of its own, "OpenLink streaming", on one of its
//! wireless cards, and the headset streams over it directly: no router in between, no other
//! traffic on the channel, and the PC's card a few metres away.
//!
//! * **Windows** (`windows.rs`): the Mobile Hotspot (`NetworkOperatorTetheringManager`), which
//!   runs on Wi-Fi Direct; it picks the band (5 or 6 GHz) and the card, and gives the headset an
//!   address and the PC's internet connection.
//! * **Linux** (`linux.rs`): a NetworkManager access-point connection with `ipv4.method shared`
//!   (NetworkManager runs DHCP and shares the PC's connection the same way). It does not work
//!   yet, so the mode is offered on Windows only ([`SUPPORTED`]); the code stays built, and
//!   still takes down a hotspot an older version left running.
//!
//! The headset joins the network once from its own Wi-Fi settings, with the password shown in
//! the window (developer mode is not involved), and remembers it; the app then finds the PC
//! with its usual broadcast discovery, so nothing about the stream itself differs from Wi-Fi.
//! In this mode the session ignores headsets on other networks (see `session.rs`), so a headset
//! still on the home network does not silently stream through the router instead.
//!
//! The hotspot only runs while the mode is selected and OpenLink is open: it is stopped when
//! the mode changes, when OpenLink exits (also on Ctrl+C in a terminal, see
//! [`install_exit_handler`]), and, after a crash, the next time OpenLink starts (a marker file
//! records that one was left running).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as platform;
#[cfg(windows)]
pub(crate) use self::windows::ip_adapters;
#[cfg(not(any(target_os = "linux", windows)))]
mod unsupported;
#[cfg(not(any(target_os = "linux", windows)))]
use unsupported as platform;

use crate::config::{ConnectionMode, HotspotBand, Settings};
use crate::session::Status;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The network's name.
pub const SSID: &str = "OpenLink streaming";
const POLL: Duration = Duration::from_millis(100);
/// How often a running hotspot is checked (turned off from the system's own settings, say).
const CHECK: Duration = Duration::from_secs(2);
/// How long to wait before trying again after the hotspot failed to start or went away.
const RETRY: Duration = Duration::from_secs(10);
/// How often the wireless cards are listed again (for the window's choice).
const ADAPTERS: Duration = Duration::from_secs(10);

/// A wireless card that can host the hotspot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adapter {
    /// What the settings keep: Windows, the adapter's GUID; Linux, the interface name.
    pub id: String,
    /// What the window shows.
    pub name: String,
}

/// An IPv4 network: the hotspot's, which the session accepts headsets from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subnet {
    pub addr: Ipv4Addr,
    pub prefix: u8,
}

impl Subnet {
    pub fn contains(self, ip: IpAddr) -> bool {
        let IpAddr::V4(ip) = ip else { return false };
        let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix.min(32))).unwrap_or(0);
        u32::from(ip) & mask == u32::from(self.addr) & mask
    }
}

impl std::fmt::Display for Subnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// What the window and the session see of the hotspot.
#[derive(Debug, Clone, Default)]
pub struct HotspotStatus {
    /// The wireless cards found, for the window's choice.
    pub adapters: Vec<Adapter>,
    /// The hotspot is up.
    pub running: bool,
    /// Its network, once known; headsets from it are accepted.
    pub subnet: Option<Subnet>,
    /// What it is doing, or why it is not running, for the window; `None` outside hotspot mode.
    pub state: Option<String>,
}

impl HotspotStatus {
    /// Whether hotspot mode takes a headset at `ip`: one on the hotspot's network, or on
    /// loopback (a `mock-headset` on this PC). Before the network's address is known, any
    /// headset is, as long as the hotspot is up.
    pub fn accepts(&self, ip: IpAddr) -> bool {
        ip.is_loopback() || (self.running && self.subnet.is_none_or(|s| s.contains(ip)))
    }
}

/// What the hotspot is started with; a change restarts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub band: HotspotBand,
    pub adapter: Adapter,
    pub password: String,
}

/// Whether hotspot mode is offered here. Windows only for now: the Linux backend does not work
/// yet. Elsewhere the option is hidden, a saved hotspot mode loads as the default one, and the service
/// never starts a hotspot.
pub const SUPPORTED: bool = cfg!(windows);

/// Whether this platform can host the hotspot on `band` at all (cards are checked on start).
pub fn band_supported(band: HotspotBand) -> bool {
    platform::band_supported(band)
}

/// Set by [`install_exit_handler`]'s handler when the process is asked to stop; the service
/// takes the hotspot down and sets [`EXIT_DONE`].
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static EXIT_DONE: AtomicBool = AtomicBool::new(false);

pub struct HotspotService {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl HotspotService {
    pub fn start(status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>) -> std::io::Result<Self> {
        install_exit_handler();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new().name("hotspot".into()).spawn(move || {
                platform::thread_init();
                run(&status, &settings, &stop);
            })?
        };
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for HotspotService {
    /// Takes the hotspot down: OpenLink is closing.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(status: &Mutex<Status>, settings: &Mutex<Settings>, stop: &AtomicBool) {
    let set = |f: &dyn Fn(&mut HotspotStatus)| f(&mut status.lock().unwrap().hotspot);
    let set_state = |text: Option<String>| {
        let mut st = status.lock().unwrap();
        if st.hotspot.state != text {
            if let Some(t) = &text {
                log::info!("hotspot: {t}");
            }
            st.hotspot.state = text;
        }
    };

    // One left running by a crash: take it down unless it is wanted again (then it is
    // restarted below with the current settings anyway).
    if marker_path().is_some_and(|p| p.exists()) {
        log::info!("hotspot: stopping the one a previous run left behind");
        platform::cleanup_stale(&read_marker());
        remove_marker();
    }

    let mut hotspot: Option<(platform::Hotspot, Config)> = None;
    let mut last_attempt: Option<Instant> = None;
    let mut last_check = Instant::now();
    let mut last_adapters: Option<Instant> = None;
    let mut adapters: Vec<Adapter> = Vec::new();

    let take_down = |hotspot: &mut Option<(platform::Hotspot, Config)>| {
        if let Some((h, _)) = hotspot.take() {
            log::info!("hotspot: stopping");
            h.stop();
            remove_marker();
        }
        set(&|h| {
            h.running = false;
            h.subnet = None;
        });
    };

    loop {
        if stop.load(Ordering::Acquire) || EXIT_REQUESTED.load(Ordering::Acquire) {
            break;
        }
        if last_adapters.is_none_or(|t| t.elapsed() >= ADAPTERS) {
            last_adapters = Some(Instant::now());
            match platform::adapters() {
                Ok(a) => adapters = a,
                Err(e) => log::warn!("hotspot: cannot list wireless cards: {e}"),
            }
            let a = adapters.clone();
            set(&move |h| h.adapters = a.clone());
        }

        let s = settings.lock().unwrap().clone();
        if !SUPPORTED || s.connection != ConnectionMode::Hotspot {
            take_down(&mut hotspot);
            set_state(None);
            last_attempt = None;
            std::thread::sleep(POLL * 2);
            continue;
        }

        let Some(adapter) = adapters.iter().find(|a| a.id == s.hotspot_adapter).or(adapters.first()).cloned() else {
            take_down(&mut hotspot);
            set_state(Some("no wireless card found to host the hotspot".into()));
            std::thread::sleep(POLL * 5);
            continue;
        };
        let want = Config { band: s.hotspot_band, adapter, password: s.hotspot_password.clone() };

        if hotspot.as_ref().is_some_and(|(_, c)| *c != want) {
            log::info!("hotspot: settings changed, restarting");
            take_down(&mut hotspot);
            last_attempt = None;
        }

        match &mut hotspot {
            None if last_attempt.is_none_or(|t| t.elapsed() >= RETRY) => {
                last_attempt = Some(Instant::now());
                set_state(Some(format!("starting on {} ({})…", want.adapter.name, want.band.label())));
                write_marker(&want);
                match platform::Hotspot::start(&want) {
                    Ok(h) => {
                        let subnet = h.subnet();
                        set(&|st| {
                            st.running = true;
                            st.subnet = subnet;
                        });
                        set_state(Some(running_text(&want, subnet)));
                        hotspot = Some((h, want));
                        last_check = Instant::now();
                    }
                    Err(e) => {
                        remove_marker();
                        set_state(Some(format!("cannot start: {e}")));
                    }
                }
            }
            None => {}
            Some((h, cfg)) if last_check.elapsed() >= CHECK => {
                last_check = Instant::now();
                match h.check() {
                    Ok(()) => {
                        // The address can come a moment after the network itself.
                        let subnet = h.subnet();
                        if status.lock().unwrap().hotspot.subnet != subnet {
                            set(&|st| st.subnet = subnet);
                            set_state(Some(running_text(cfg, subnet)));
                        }
                    }
                    Err(e) => {
                        take_down(&mut hotspot);
                        last_attempt = Some(Instant::now());
                        set_state(Some(format!("{e}; starting it again in {} s", RETRY.as_secs())));
                    }
                }
            }
            Some(_) => {}
        }
        std::thread::sleep(POLL);
    }

    take_down(&mut hotspot);
    set_state(None);
    EXIT_DONE.store(true, Ordering::Release);
    if EXIT_REQUESTED.load(Ordering::Acquire) {
        platform::after_exit_request();
    }
}

/// `openlink --hotspot-selftest [5|6] [SECONDS]`: starts the hotspot with the saved card and
/// password on the given band (default 5), reports its network, keeps it up for SECONDS
/// (default 15) and stops it, without the session or the saved connection mode.
pub fn selftest(args: &[String]) -> Result<(), String> {
    if !SUPPORTED {
        return Err("PC hotspot mode is only available on Windows for now".into());
    }
    let band = match args.first().map(String::as_str) {
        None | Some("5") => HotspotBand::FiveGHz,
        Some("6") => HotspotBand::SixGHz,
        Some(other) => return Err(format!("band {other}: 5 or 6")),
    };
    let secs: u64 = args.get(1).map_or(Ok(15), |s| s.parse().map_err(|_| format!("bad duration {s}")))?;
    platform::thread_init();
    install_exit_handler();
    let s = Settings::load();
    let adapters = platform::adapters()?;
    for a in &adapters {
        log::info!("wireless card: {} [{}]", a.name, a.id);
    }
    let adapter = adapters
        .iter()
        .find(|a| a.id == s.hotspot_adapter)
        .or(adapters.first())
        .cloned()
        .ok_or("no wireless card found")?;
    let cfg = Config { band, adapter, password: s.hotspot_password };
    log::info!("starting \"{SSID}\" on {} ({}), password {}", cfg.adapter.name, band.label(), cfg.password);
    write_marker(&cfg);
    let mut h = match platform::Hotspot::start(&cfg) {
        Ok(h) => h,
        Err(e) => {
            remove_marker();
            return Err(e);
        }
    };
    let started = Instant::now();
    let mut subnet = None;
    while started.elapsed() < Duration::from_secs(secs) && !EXIT_REQUESTED.load(Ordering::Acquire) {
        if let Err(e) = h.check() {
            log::error!("{e}");
            break;
        }
        let now = h.subnet();
        if now != subnet {
            log::info!("hotspot network: {}", now.map_or("unknown".into(), |s| s.to_string()));
            subnet = now;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    log::info!("stopping");
    h.stop();
    remove_marker();
    EXIT_DONE.store(true, Ordering::Release);
    Ok(())
}

fn running_text(cfg: &Config, subnet: Option<Subnet>) -> String {
    let net = subnet.map_or(String::new(), |s| format!(", {s}"));
    format!("running on {} ({}{net})", cfg.adapter.name, cfg.band.label())
}

/// Takes the hotspot down when the process is told to stop from outside the window: Ctrl+C
/// or closing the terminal on Windows (console control handler), SIGINT/SIGTERM on Linux. The
/// handler asks the service to stop it and waits a few seconds for that before the process
/// ends as it would have.
fn install_exit_handler() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(platform::install_exit_handler);
}

/// Called from the platform's handler: asks the service to stop and waits for it (up to a
/// few seconds, so a stuck service cannot keep the process alive).
#[cfg_attr(not(windows), allow(dead_code))]
fn request_exit_and_wait() {
    EXIT_REQUESTED.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !EXIT_DONE.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The marker that a hotspot is up; it holds what the platform needs to undo it (Windows:
/// the Mobile Hotspot settings it replaced, on systems without per-session settings).
fn marker_path() -> Option<PathBuf> {
    crate::config::Settings::path().and_then(|p| p.parent().map(|d| d.join("hotspot-active")))
}

fn write_marker(cfg: &Config) {
    let Some(p) = marker_path() else { return };
    let _ = std::fs::create_dir_all(p.parent().unwrap_or(&p));
    let _ = std::fs::write(&p, format!("adapter={}\n", cfg.adapter.id));
}

/// Adds lines to the marker (the platform's undo information).
fn append_marker(text: &str) {
    let Some(p) = marker_path() else { return };
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    let _ = std::fs::write(&p, old + text);
}

fn read_marker() -> String {
    marker_path().and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()
}

fn remove_marker() {
    if let Some(p) = marker_path() {
        let _ = std::fs::remove_file(p);
    }
}

/// A `key=value` line of the marker.
fn marker_value<'a>(marker: &'a str, key: &str) -> Option<&'a str> {
    marker.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_contains() {
        let s = Subnet { addr: Ipv4Addr::new(192, 168, 137, 1), prefix: 24 };
        assert!(s.contains(Ipv4Addr::new(192, 168, 137, 42).into()));
        assert!(!s.contains(Ipv4Addr::new(192, 168, 1, 42).into()));
        assert!(Subnet { addr: Ipv4Addr::new(10, 0, 0, 1), prefix: 0 }.contains(Ipv4Addr::new(1, 2, 3, 4).into()));
    }

    #[test]
    fn accepts_only_the_hotspot_network() {
        let mut st = HotspotStatus::default();
        assert!(!st.accepts(Ipv4Addr::new(192, 168, 1, 5).into()));
        assert!(st.accepts(Ipv4Addr::LOCALHOST.into()));
        st.running = true;
        assert!(st.accepts(Ipv4Addr::new(192, 168, 1, 5).into()));
        st.subnet = Some(Subnet { addr: Ipv4Addr::new(192, 168, 137, 1), prefix: 24 });
        assert!(!st.accepts(Ipv4Addr::new(192, 168, 1, 5).into()));
        assert!(st.accepts(Ipv4Addr::new(192, 168, 137, 5).into()));
    }

    #[test]
    fn marker_values() {
        let m = "adapter={abc}\nold_ssid=Home=Net\n";
        assert_eq!(marker_value(m, "adapter"), Some("{abc}"));
        assert_eq!(marker_value(m, "old_ssid"), Some("Home=Net"));
        assert_eq!(marker_value(m, "old"), None);
    }
}
