//! `openlink`: the desktop app.
//!
//! Runs the headset session in the background and shows a settings/status window. Closing the
//! window leaves it running in the system tray (see [`tray`]).
//! `openlink --headless` runs the session without a window (for servers or debugging).
//! While a headset is connected, its audio reaches the PC (see [`audio`]).
//! `openlink --dump-video PATH` also writes every encoded frame to PATH as raw H.265.
//! `openlink --headless --gather-logs SECONDS` gathers logs as the window's "Gather logs" does
//! for that long, prints where the zip went and exits.
//!
//! On Windows it is a windowed program, so opening it does not also open a terminal; its log
//! is in the statistics window. Started from a terminal, it writes its log there too.

// Without a console of its own; `main` attaches to the terminal it was started from, if any.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod abr;
mod audio;
mod config;
#[cfg(windows)]
mod elevate;
mod encoder;
mod firewall;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc_compat;
mod gui;
mod hotspot;
mod logbuf;
mod logcapture;
mod session;
mod setup;
mod stats;
mod stats_window;
mod tray;
#[cfg(target_os = "linux")]
mod steamvr_gpu;
mod usb;
#[cfg(any(target_os = "linux", windows))]
mod video;

use config::Settings;
use session::{Session, Status};
use std::sync::{Arc, Mutex};

fn main() {
    #[cfg(windows)]
    attach_parent_console();
    logbuf::init();

    let args: Vec<String> = std::env::args().collect();
    // The GUI's "Install audio devices", run elevated: installs and exits.
    #[cfg(windows)]
    if let Some(i) = args.iter().position(|a| a == audio::install::INSTALL_FLAG) {
        let report = args.get(i + 1).map(std::path::Path::new);
        std::process::exit(audio::install::install_main(report));
    }
    // The GUI's "Allow" for the firewall, likewise.
    #[cfg(windows)]
    if let Some(i) = args.iter().position(|a| a == firewall::ALLOW_FLAG) {
        let report = args.get(i + 1).map(std::path::Path::new);
        std::process::exit(firewall::allow_main(report));
    }
    let headless = args.iter().any(|a| a == "--headless");
    #[cfg(any(target_os = "linux", windows))]
    if let Some(i) = args.iter().position(|a| a == "--encode-selftest") {
        if let Err(e) = video::selftest(&args[i + 1..]) {
            log::error!("selftest: {e}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Some(i) = args.iter().position(|a| a == "--convert-selftest") {
        if let Err(e) = video::convert_selftest(&args[i + 1..]) {
            log::error!("convert selftest: {e}");
            std::process::exit(1);
        }
        return;
    }
    #[cfg(any(target_os = "linux", windows))]
    if let Some(i) = args.iter().position(|a| a == "--smooth-selftest") {
        if let Err(e) = video::smooth_selftest(&args[i + 1..]) {
            log::error!("smooth selftest: {e}");
            std::process::exit(1);
        }
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--hotspot-selftest") {
        if let Err(e) = hotspot::selftest(&args[i + 1..]) {
            log::error!("hotspot selftest: {e}");
            std::process::exit(1);
        }
        return;
    }
    // Started again from its shortcut while it runs in the background: that one shows itself.
    if args.len() == 1 && tray::show_running() {
        log::info!("OpenLink is already running: its window was brought up");
        return;
    }
    let settings = Arc::new(Mutex::new(Settings::load()));
    let status = Arc::new(Mutex::new(Status::default()));

    let session = match Session::start(status.clone(), settings.clone()) {
        Ok(s) => Some(s),
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("OpenLink is probably already running: its network ports are in use. Quit the other one (it may be in the system tray) and start this again. ({e})")
            } else {
                format!("Cannot open the network ports: {e}")
            };
            log::error!("{msg}");
            status.lock().unwrap().last_error = Some(msg);
            None
        }
    };

    #[cfg(any(target_os = "linux", windows))]
    let _video = {
        let dump = args
            .iter()
            .position(|a| a == "--dump-video")
            .and_then(|i| args.get(i + 1))
            .map(std::path::PathBuf::from);
        let sink = session.as_ref().and_then(|s| s.link().ok());
        match video::VideoService::start(status.clone(), settings.clone(), sink, dump) {
            Ok(v) => Some(v),
            Err(e) => {
                log::error!("cannot listen for the driver's video link: {e}");
                None
            }
        }
    };

    let _usb = usb::UsbService::start(status.clone(), settings.clone())
        .map_err(|e| log::error!("cannot start the USB service: {e}"))
        .ok();

    let hotspot = hotspot::HotspotService::start(status.clone(), settings.clone())
        .map_err(|e| log::error!("cannot start the hotspot service: {e}"))
        .ok();

    #[cfg(target_os = "linux")]
    steamvr_gpu::start(status.clone());

    let _audio = session.as_ref().and_then(|s| s.link().ok()).and_then(|link| {
        audio::AudioService::start(link, settings.clone()).map_err(|e| log::error!("cannot start audio: {e}")).ok()
    });

    let log_capture = logcapture::LogCapture::new(status.clone(), settings.clone());
    if headless {
        if session.is_none() {
            std::process::exit(1);
        }
        // `--gather-logs SECONDS`: the window's "Gather logs" for that long, then exit.
        if let Some(i) = args.iter().position(|a| a == "--gather-logs") {
            let secs = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(60);
            log_capture.start();
            std::thread::sleep(std::time::Duration::from_secs(secs));
            match log_capture.finish_on_exit() {
                Some(p) => println!("{}", p.display()),
                None => std::process::exit(1),
            }
            drop(hotspot);
            drop(session);
            return;
        }
        loop {
            std::thread::park();
        }
    }

    // Without a session there is nothing worth keeping in the background.
    if let Err(e) = gui::run(status, settings, log_capture.clone(), session.is_some()) {
        log::error!("GUI failed: {e}");
    }
    // Logs being gathered when OpenLink was quit are packed, not lost.
    log_capture.finish_on_exit();
    // OpenLink ends here, and its hotspot with it.
    drop(hotspot);
    drop(session);
}

/// Windows: a windowed program has no terminal, so its log and `--headless` or self-test
/// output would go nowhere when started from one. Attaching to the parent's console (if it has
/// one; none when started from Explorer) sends them there. The shell does not wait for a
/// windowed program, so its prompt may come back before the output.
#[cfg(windows)]
fn attach_parent_console() {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    // SAFETY: plain call; failing just means there is no console to attach to.
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}
