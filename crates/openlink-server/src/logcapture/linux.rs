//! What Linux has to say: Steam's folders, the journal, and the tools that describe GPUs, audio
//! and the network. Tools that are not installed are skipped.

use super::{unix_secs, Cmd};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Steam's root folders: native and Flatpak; the usual symlinks resolved, so one install is
/// not gathered twice.
pub fn steam_roots() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else { return Vec::new() };
    let mut roots: Vec<PathBuf> = Vec::new();
    for p in [
        ".steam/root",
        ".steam/steam",
        ".local/share/Steam",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam",
    ] {
        if let Ok(real) = home.join(p).canonicalize() {
            if real.is_dir() && !roots.contains(&real) {
                roots.push(real);
            }
        }
    }
    roots
}

/// Name in the archive for the `i`th Steam root (a second one is the Flatpak's, usually).
fn root_name(base: &str, i: usize) -> &'static str {
    match (base, i) {
        ("logs", 0) => "steam-logs",
        ("logs", _) => "steam-logs-2",
        ("dumps", 0) => "steam",
        _ => "steam-2",
    }
}

pub fn log_dirs() -> Vec<(PathBuf, &'static str)> {
    steam_roots()
        .into_iter()
        .enumerate()
        .map(|(i, r)| (r.join("logs"), root_name("logs", i)))
        .filter(|(d, _)| d.is_dir())
        .collect()
}

/// Steam's crash reporter writes minidumps (SteamVR's processes included) to /tmp/dumps.
pub fn dump_dirs() -> Vec<(PathBuf, &'static str)> {
    let mut dirs = vec![(PathBuf::from("/tmp/dumps"), "tmp-dumps")];
    for (i, r) in steam_roots().into_iter().enumerate() {
        dirs.push((r.join("dumps"), root_name("dumps", i)));
    }
    dirs
}

/// SteamVR's settings, room setup and OpenLink driver settings, by name in the archive.
pub fn settings_files() -> Vec<(PathBuf, &'static str)> {
    let mut files = Vec::new();
    if let Some(root) = steam_roots().into_iter().next() {
        let config = root.join("config");
        files.push((config.join("steamvr.vrsettings"), "steamvr.vrsettings"));
        files.push((config.join("chaperone_info.vrchap"), "chaperone_info.vrchap"));
        files.push((config.join("openlink"), "steam-config-openlink"));
        files.push((config.join("vrappconfig"), "vrappconfig"));
        files.push((config.join("steamapps.vrmanifest"), "steamapps.vrmanifest"));
    }
    files
}

pub fn openvr_paths() -> Option<PathBuf> {
    let p = dirs::config_dir()?.join("openvr").join("openvrpaths.vrpath");
    p.is_file().then_some(p)
}

pub fn commands(since: SystemTime, _dir: &Path) -> Vec<Cmd> {
    let since = format!("@{}", unix_secs(since).saturating_sub(2));
    let long = Duration::from_secs(60);
    vec![
        // What happened meanwhile.
        Cmd::new("journal-system", "journalctl", &["--no-pager", "-o", "short-iso-precise", "--since", &since]).timeout(long),
        Cmd::new("journal-user", "journalctl", &["--user", "--no-pager", "-o", "short-iso-precise", "--since", &since])
            .timeout(long),
        // The kernel since boot: GPU driver errors, USB and Wi-Fi resets.
        Cmd::new("kernel-since-boot", "journalctl", &["-k", "-b", "--no-pager", "-o", "short-iso-precise"]).timeout(long),
        Cmd::new("dmesg", "dmesg", &["-T"]),
        // Crashes meanwhile, with their stacks (vrserver, vrcompositor, OpenLink).
        Cmd::new("coredumps", "coredumpctl", &["--no-pager", "info", "--since", &since]).timeout(Duration::from_secs(120)),
        // The machine.
        Cmd::new("uname", "uname", &["-a"]),
        Cmd::new("os-release", "cat", &["/etc/os-release"]),
        Cmd::new("kernel-cmdline", "cat", &["/proc/cmdline"]),
        Cmd::new("lscpu", "lscpu", &[]),
        Cmd::new("memory", "free", &["-h"]),
        Cmd::new("lspci", "lspci", &["-nnk"]),
        Cmd::new("lsusb", "lsusb", &["-t"]),
        Cmd::new("lsusb-devices", "lsusb", &[]),
        Cmd::new("lsmod", "lsmod", &[]),
        Cmd::new("sensors", "sensors", &[]),
        Cmd::new("uptime", "uptime", &[]),
        // Graphics.
        Cmd::new("vulkaninfo-summary", "vulkaninfo", &["--summary"]),
        Cmd::new("vulkaninfo", "vulkaninfo", &[]).timeout(long),
        Cmd::new("nvidia-smi", "nvidia-smi", &["-q"]),
        Cmd::new("glxinfo", "glxinfo", &["-B"]),
        Cmd::new("drm-cards", "sh", &["-c", "for c in /sys/class/drm/card*; do echo \"$c: $(cat $c/device/vendor 2>/dev/null) $(cat $c/device/device 2>/dev/null) driver=$(basename $(readlink $c/device/driver) 2>/dev/null) status=$(cat $c/status 2>/dev/null)\"; done; ls -l /dev/dri/"]),
        Cmd::new("gpu-switching", "sh", &["-c", "prime-select query 2>&1; envycontrol --query 2>&1; supergfxctl -g 2>&1; switcherooctl list 2>&1; true"]),
        Cmd::new("session", "sh", &["-c", "loginctl show-session \"$XDG_SESSION_ID\" 2>&1; echo; xrandr --verbose 2>&1 | head -200"]),
        // Audio.
        Cmd::new("pactl-info", "pactl", &["info"]),
        Cmd::new("pactl-list", "pactl", &["list"]),
        Cmd::new("wpctl-status", "wpctl", &["status"]),
        Cmd::new("pw-dump", "pw-dump", &[]),
        Cmd::new("audio-services", "systemctl", &["--user", "--no-pager", "status", "pipewire", "pipewire-pulse", "wireplumber"]),
        // Network: addresses, Wi-Fi link and channel, firewalls, UDP buffers, OpenLink's ports.
        Cmd::new("ip-addr", "ip", &["-details", "addr"]),
        Cmd::new("ip-route", "sh", &["-c", "ip route show table all; ip -6 route show table all"]),
        Cmd::new("ip-link-stats", "ip", &["-s", "-s", "link"]),
        Cmd::new("iw-dev", "iw", &["dev"]),
        Cmd::new("wifi-links", "sh", &["-c", "for i in /sys/class/net/*; do [ -d $i/wireless ] || [ -d $i/phy80211 ] || continue; n=$(basename $i); echo \"== $n\"; iw dev $n link; iw dev $n info; iw dev $n station dump; done"]),
        Cmd::new("iw-phy", "iw", &["phy"]),
        Cmd::new("iw-reg", "iw", &["reg", "get"]),
        Cmd::new("rfkill", "rfkill", &["list"]),
        Cmd::new("nmcli", "sh", &["-c", "nmcli general; echo; nmcli device; echo; nmcli -f all device wifi list 2>&1 | head -60; echo; nmcli connection show --active"]),
        Cmd::new("sockets", "ss", &["-tulpna"]),
        Cmd::new("sysctl-net", "sysctl", &["net.core.rmem_max", "net.core.wmem_max", "net.core.rmem_default", "net.core.wmem_default", "net.ipv4.udp_mem"]),
        Cmd::new("firewall", "sh", &["-c", "firewall-cmd --state 2>&1 && firewall-cmd --list-all 2>&1; ufw status verbose 2>&1; true"]),
        // Processes, heaviest first.
        Cmd::new("processes", "ps", &["-eo", "pid,ppid,user,pcpu,pmem,rss,nlwp,etime,args", "--sort=-pcpu"]),
        Cmd::new("flatpak", "flatpak", &["list", "--columns=application,version,branch,installation"]),
    ]
}

/// What OpenLink knows itself: the GPUs it could encode on.
pub fn extra(dir: &Path, _since: SystemTime, notes: &mut Vec<String>) {
    let text = match openlink_protocol::gpu::list() {
        Ok(gpus) => {
            let best = openlink_protocol::gpu::best(&gpus).map(|g| format!("{g:?}"));
            let mut t: String = gpus.iter().map(|g| format!("{g:?}\n")).collect();
            t.push_str(&format!("\npicked: {best:?}\nOPENLINK_RENDER_NODE={:?}\n", std::env::var("OPENLINK_RENDER_NODE").ok()));
            t
        }
        Err(e) => {
            notes.push(format!("listing GPUs: {e}"));
            format!("cannot list GPUs: {e}\n")
        }
    };
    let _ = std::fs::write(dir.join("system").join("openlink-gpus.txt"), text);
}

pub fn show_in_folder(path: &Path) {
    // Most file managers implement FileManager1, which selects the file; fall back to opening
    // the folder.
    let uri = format!("file://{}", path.display());
    let selected = std::process::Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.FileManager1",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
            &format!("array:string:{uri}"),
            "string:",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !selected {
        if let Some(dir) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
        }
    }
}
