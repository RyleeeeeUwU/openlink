//! Linux: a NetworkManager access point, through `nmcli`.
//!
//! The connection is an ordinary NetworkManager profile named after the network, in AP mode
//! with `ipv4.method shared` (NetworkManager runs DHCP for the headset, 10.42.0.0/24 by
//! default, and shares the PC's own connection). It is made when the hotspot starts and
//! deleted when it stops, so it never comes back on its own; one left by a crash is deleted
//! the next time OpenLink starts.
//!
//! NetworkManager's band setting only knows 2.4 GHz ("bg") and 5 GHz ("a"), so this hotspot is
//! 5 GHz only for now.

use super::{Adapter, Config, Subnet, SSID};
use crate::config::HotspotBand;
use std::net::Ipv4Addr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

pub fn thread_init() {}

pub fn band_supported(band: HotspotBand) -> bool {
    band == HotspotBand::FiveGHz
}

static SIGNALLED: AtomicBool = AtomicBool::new(false);

pub fn install_exit_handler() {
    /// SIGINT/SIGTERM: ask the service to stop the hotspot; it then ends the process
    /// ([`after_exit_request`]). A second signal ends it at once.
    extern "C" fn handler(_sig: libc::c_int) {
        if SIGNALLED.swap(true, Ordering::AcqRel) {
            // SAFETY: async-signal-safe.
            unsafe { libc::_exit(130) };
        }
        super::EXIT_REQUESTED.store(true, Ordering::Release);
    }
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only touches atomics (and `_exit`), which is signal-safe.
        unsafe { libc::signal(sig, handler as *const () as libc::sighandler_t) };
    }
}

pub fn after_exit_request() {
    std::process::exit(130);
}

pub fn adapters() -> Result<Vec<Adapter>, String> {
    let out = nmcli(&["-t", "-f", "DEVICE,TYPE", "device"])?;
    Ok(out
        .lines()
        .filter_map(|l| l.strip_suffix(":wifi"))
        .map(|dev| {
            let dev = dev.replace("\\:", ":");
            let product = nmcli(&["-g", "GENERAL.PRODUCT", "device", "show", &dev]).unwrap_or_default();
            let product = product.trim();
            Adapter {
                name: if product.is_empty() { dev.clone() } else { format!("{dev} ({product})") },
                id: dev,
            }
        })
        .collect())
}

pub struct Hotspot {
    device: String,
}

impl Hotspot {
    pub fn start(cfg: &Config) -> Result<Self, String> {
        if cfg.band != HotspotBand::FiveGHz {
            return Err("NetworkManager cannot host a 6 GHz hotspot; pick 5 GHz".into());
        }
        // A stale one would make the name ambiguous.
        let _ = nmcli(&["connection", "delete", "id", SSID]);
        nmcli(&[
            "connection", "add",
            "type", "wifi",
            "ifname", &cfg.adapter.id,
            "con-name", SSID,
            "autoconnect", "no",
            "ssid", SSID,
            "802-11-wireless.mode", "ap",
            "802-11-wireless.band", "a",
            "ipv4.method", "shared",
            "ipv6.method", "disabled",
            "wifi-sec.key-mgmt", "wpa-psk",
            "wifi-sec.psk", &cfg.password,
        ])
        .map_err(|e| format!("cannot create the hotspot: {e}"))?;
        if let Err(e) = nmcli(&["connection", "up", "id", SSID]) {
            let _ = nmcli(&["connection", "delete", "id", SSID]);
            return Err(format!("cannot start the hotspot on {}: {e}", cfg.adapter.id));
        }
        Ok(Self { device: cfg.adapter.id.clone() })
    }

    pub fn check(&mut self) -> Result<(), String> {
        match nmcli(&["-g", "GENERAL.STATE", "connection", "show", "id", SSID]) {
            Ok(s) if s.trim() == "activated" || s.trim() == "activating" => Ok(()),
            Ok(_) | Err(_) => Err("the hotspot went down".into()),
        }
    }

    pub fn subnet(&self) -> Option<Subnet> {
        let out = nmcli(&["-g", "IP4.ADDRESS", "device", "show", &self.device]).ok()?;
        let (addr, prefix) = out.split(" | ").next()?.trim().split_once('/')?;
        Some(Subnet { addr: addr.parse::<Ipv4Addr>().ok()?, prefix: prefix.parse().ok()? })
    }

    pub fn stop(self) {
        if let Err(e) = nmcli(&["connection", "delete", "id", SSID]) {
            log::warn!("hotspot: cannot remove it: {e}");
        }
    }
}

pub fn cleanup_stale(_marker: &str) {
    let _ = nmcli(&["connection", "delete", "id", SSID]);
}

fn nmcli(args: &[&str]) -> Result<String, String> {
    let out = Command::new("nmcli").args(args).output().map_err(|e| format!("cannot run nmcli (is NetworkManager installed?): {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}
