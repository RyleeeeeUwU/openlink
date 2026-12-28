//! Notices a VPN that is running on this PC, for a warning while no headset connects, and gets the
//! ones that can be told to out of the way.
//!
//! VPN apps can keep devices on the local network away from the PC (NordVPN's "Stay invisible on
//! LAN", kill switches), with filters of their own that Windows Firewall's rules do not show. The
//! headset then just never appears: discovery is a broadcast on the LAN or a multicast on the USB
//! cable's network link, and OpenLink cannot tell a dropped one from one never sent. So all it can
//! do is say that a VPN is there. The warning goes away once a headset is connected, as that VPN is
//! evidently not in the way.
//!
//! A VPN is recognised by its network adapter being up. Whether traffic is routed through it says
//! little: a tester's NordVPN adapter was up without a default route. Mesh networks (Tailscale and
//! the like) are left out: they carry only their own addresses and usually run all the time, so
//! the warning would never go away. Windows' built-in VPN connections are not noticed: their
//! adapters are of the same type (PPP) as a broadband modem's.
//!
//! Some VPN apps come with a command-line tool ([`Fix`]). It is only ever run when the user presses
//! the button that says what it does: the VPN may be there to protect them, it is not known to be
//! what keeps the headset out, and dropping it by ourselves would expose their traffic. Where the
//! tool can let the local network in and leave the VPN connected, that is what is asked of it.

use crate::session::Status;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CHECK_EVERY: Duration = Duration::from_secs(5);
/// NordVPN's program is its app as well: it need not end when it has done what it was told.
const FIX_TIMEOUT: Duration = Duration::from_secs(20);

/// What the window shows.
#[derive(Debug, Clone, Default)]
pub struct VpnStatus {
    /// The VPNs running, by the name of their adapter.
    pub running: Vec<String>,
    /// How to get one of them out of the way, if we can.
    pub fix: Option<Fix>,
    pub fixing: bool,
    /// Why that did not work.
    pub error: Option<String>,
    /// The VPNs that were running when one was told to let the local network in: they still run,
    /// but are not in the way any more.
    allowed: Vec<String>,
}

impl VpnStatus {
    /// Whether to warn about them.
    pub fn in_the_way(&self) -> bool {
        !self.running.is_empty() && self.running != self.allowed
    }
}

/// A VPN app's own command for letting the headset in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    /// What the button says.
    pub label: &'static str,
    /// The VPN stays connected (and its adapter up).
    keeps_vpn: bool,
    program: PathBuf,
    args: &'static [&'static str],
}

/// The apps that can be told, by (part of) their adapter's name or description, lowercase; what the
/// button says; whether the VPN stays connected; the program; and its arguments. On Windows the
/// program is in `Program Files`, elsewhere on the PATH. NordVPN can let the local network in from
/// the command line on Linux only.
#[cfg(windows)]
const FIXES: [(&str, &str, bool, &str, &[&str]); 2] = [
    ("nord", "Disconnect NordVPN", false, r"NordVPN\NordVPN.exe", &["-d"]),
    ("mullvad", "Allow in Mullvad", true, r"Mullvad VPN\resources\mullvad.exe", &["lan", "set", "allow"]),
];
#[cfg(not(windows))]
const FIXES: [(&str, &str, bool, &str, &[&str]); 2] = [
    ("nord", "Allow in NordVPN", true, "nordvpn", &["set", "lan-discovery", "enable"]),
    ("mullvad", "Allow in Mullvad", true, "mullvad", &["lan", "set", "allow"]),
];

fn fix_for(vpns: &[Adapter], find: impl Fn(&str) -> Option<PathBuf>) -> Option<Fix> {
    FIXES.iter().find_map(|&(adapter, label, keeps_vpn, program, args)| {
        vpns.iter().any(|v| v.text().contains(adapter)).then_some(())?;
        Some(Fix { label, keeps_vpn, program: find(program)?, args })
    })
}

#[cfg(windows)]
fn find_program(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(std::env::var_os("ProgramFiles")?).join(name);
    p.is_file().then_some(p)
}

#[cfg(not(windows))]
fn find_program(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// Mesh networks, by (part of) their adapter's name or description, lowercase.
const MESH: [&str; 6] = ["tailscale", "zerotier", "hamachi", "radmin", "netbird", "nebula"];
/// VPNs whose adapters pose as Ethernet cards, by (part of) their name or description, lowercase.
const VPN: [&str; 8] =
    ["vpn", "wireguard", "wintun", "nordlynx", "tap-windows", "anyconnect", "pangp", "fortinet virtual"];

/// A network adapter that is up.
struct Adapter {
    /// As the system's network settings show it.
    name: String,
    description: String,
    /// It carries bare IP packets into a program, which is what VPNs do.
    tunnel: bool,
}

impl Adapter {
    fn text(&self) -> String {
        format!("{} {}", self.name, self.description).to_lowercase()
    }

    fn is_vpn(&self) -> bool {
        let text = self.text();
        let any = |words: &[&str]| words.iter().any(|w| text.contains(w));
        !any(&MESH) && (self.tunnel || any(&VPN))
    }
}

/// Starts the background check, which keeps [`Status::vpn`] up to date.
pub fn start(status: Arc<Mutex<Status>>) {
    let spawned = std::thread::Builder::new().name("vpn".into()).spawn(move || {
        let mut shown: Vec<String> = Vec::new();
        loop {
            let vpns: Vec<Adapter> = adapters().into_iter().filter(Adapter::is_vpn).collect();
            let mut found: Vec<String> = vpns.iter().map(|a| a.name.clone()).collect();
            found.sort();
            if found != shown {
                if found.is_empty() {
                    log::info!("VPN: none running any more");
                } else {
                    log::warn!("VPN: {} is running and may keep the headset from connecting", found.join(", "));
                }
                let mut st = status.lock().unwrap();
                st.vpn.running = found.clone();
                st.vpn.fix = fix_for(&vpns, find_program);
                st.vpn.error = None;
                drop(st);
                shown = found;
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
    if let Err(e) = spawned {
        log::error!("cannot start the VPN check: {e}");
    }
}

/// Runs the app's command, in the background. The check notices what became of the VPN.
pub fn apply(fix: &Fix, status: &Arc<Mutex<Status>>) {
    let before = {
        let mut st = status.lock().unwrap();
        if st.vpn.fixing {
            return;
        }
        st.vpn.fixing = true;
        st.vpn.error = None;
        st.vpn.running.clone()
    };
    let (fix, status) = (fix.clone(), status.clone());
    std::thread::spawn(move || {
        let result = run(&fix);
        match &result {
            Ok(()) => log::info!("VPN: \"{}\" done", fix.label),
            Err(e) => log::error!("VPN: \"{}\" failed: {e}", fix.label),
        }
        let mut st = status.lock().unwrap();
        st.vpn.fixing = false;
        match result {
            Ok(()) if fix.keeps_vpn => st.vpn.allowed = before,
            Ok(()) => {}
            Err(e) => st.vpn.error = Some(e),
        }
    });
}

fn run(fix: &Fix) -> Result<(), String> {
    let name = fix.program.display();
    let mut cmd = Command::new(&fix.program);
    // Its output is not read: the pipe of a program that stays would never end.
    cmd.args(fix.args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot run {name}: {e}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => return Err(format!("{name} {} failed ({s})", fix.args.join(" "))),
            Ok(None) if started.elapsed() < FIX_TIMEOUT => std::thread::sleep(Duration::from_millis(100)),
            // Not killed: it may be the VPN's app itself, which shows whatever went wrong.
            Ok(None) if fix.keeps_vpn => return Err(format!("{name} {} did not finish", fix.args.join(" "))),
            Ok(None) => return Ok(()),
            Err(e) => return Err(format!("cannot wait for {name}: {e}")),
        }
    }
}

/// What to tell the user about the running `vpns`.
pub fn advice(vpns: &[String]) -> String {
    format!(
        "Running now: {}. A VPN can block the headset, over Wi-Fi and over the USB cable. If it does not connect, \
         disconnect the VPN and quit its app, or allow local network (LAN) access in its settings.",
        vpns.join(", ")
    )
}

#[cfg(windows)]
fn adapters() -> Vec<Adapter> {
    use windows::Win32::NetworkManagement::IpHelper::IF_TYPE_PROP_VIRTUAL;
    crate::hotspot::ip_adapters()
        .into_iter()
        .filter(|a| a.up)
        // What WireGuard's, Wintun's and OpenVPN's drivers call themselves.
        .map(|a| Adapter { tunnel: a.if_type == IF_TYPE_PROP_VIRTUAL, name: a.friendly_name, description: a.description })
        .collect()
}

#[cfg(target_os = "linux")]
fn adapters() -> Vec<Adapter> {
    /// `ARPHRD_NONE`: TUN devices and WireGuard. (A virtual machine's TAP is an Ethernet card.)
    const NO_LINK_LAYER: &str = "65534";
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let read = |file: &str| std::fs::read_to_string(e.path().join(file)).ok();
            let flags = u32::from_str_radix(read("flags")?.trim().trim_start_matches("0x"), 16).ok()?;
            // `operstate` stays "unknown" for these; `carrier` is 0 for a TUN no program holds open.
            let up = flags & libc::IFF_UP as u32 != 0 && read("carrier").is_some_and(|c| c.trim() == "1");
            up.then(|| Adapter {
                name: e.file_name().to_string_lossy().into_owned(),
                description: String::new(),
                tunnel: read("type").is_some_and(|t| t.trim() == NO_LINK_LAYER),
            })
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn adapters() -> Vec<Adapter> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_vpn(name: &str, description: &str, tunnel: bool) -> bool {
        Adapter { name: name.into(), description: description.into(), tunnel }.is_vpn()
    }

    #[test]
    fn tells_vpns_from_other_adapters() {
        // From testers' PCs.
        assert!(is_vpn("NordLynx", "NordLynx Tunnel", true));
        assert!(is_vpn("Connessione alla rete locale (LAN)", "TAP-NordVPN Windows Adapter V9", false));
        assert!(is_vpn("OpenVPN Data Channel Offload for NordVPN", "OpenVPN Data Channel Offload", true));
        assert!(!is_vpn("Ethernet", "Realtek PCIe GbE Family Controller", false));
        assert!(!is_vpn("Ethernet 2", "UsbNcm Host Device", false), "the headset's own cable");
        // Linux only has the interface's name.
        assert!(is_vpn("wg0", "", true));
        assert!(is_vpn("tun0", "", true));
        assert!(!is_vpn("enp8s0", "", false));
        assert!(!is_vpn("vnet0", "", false), "a virtual machine's");
    }

    #[test]
    fn offers_a_fix_only_where_the_app_is_there() {
        let nord = [Adapter { name: "NordLynx".into(), description: "NordLynx Tunnel".into(), tunnel: true }];
        let other = [Adapter { name: "wg0".into(), description: String::new(), tunnel: true }];
        let installed = |p: &str| Some(PathBuf::from(p));
        assert!(fix_for(&nord, installed).unwrap().label.contains("NordVPN"));
        assert_eq!(fix_for(&nord, |_| None), None);
        assert_eq!(fix_for(&other, installed), None);
        assert_eq!(fix_for(&[], installed), None);
    }

    #[test]
    fn a_vpn_that_lets_the_headset_in_is_not_in_the_way() {
        let mut st = VpnStatus::default();
        assert!(!st.in_the_way());
        st.running = vec!["wg0-mullvad".into()];
        assert!(st.in_the_way());
        st.allowed = st.running.clone();
        assert!(!st.in_the_way());
        st.running.push("tun0".into());
        assert!(st.in_the_way(), "another one was started");
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_command_that_fails() {
        let fix = |program: &str| Fix { label: "", keeps_vpn: true, program: program.into(), args: &[] };
        assert_eq!(run(&fix("true")), Ok(()));
        assert!(run(&fix("false")).is_err());
        assert!(run(&fix("/nonexistent")).is_err());

        // As the button does it.
        let press = |program: &str| {
            let status = Arc::new(Mutex::new(Status::default()));
            status.lock().unwrap().vpn.running = vec!["nordlynx".into()];
            apply(&fix(program), &status);
            while status.lock().unwrap().vpn.fixing {
                std::thread::sleep(Duration::from_millis(10));
            }
            let vpn = status.lock().unwrap().vpn.clone();
            (vpn.in_the_way(), vpn.error.is_some())
        };
        assert_eq!(press("true"), (false, false));
        assert_eq!(press("false"), (true, true));
    }

    #[test]
    fn mesh_networks_are_not_warned_about() {
        assert!(!is_vpn("tailscale0", "", true));
        assert!(!is_vpn("Tailscale", "Tailscale Tunnel", true));
        assert!(!is_vpn("Hamachi", "LogMeIn Hamachi Virtual Ethernet Adapter", false));
        assert!(!is_vpn("Radmin VPN", "Famatech Radmin VPN Ethernet Adapter", false));
    }
}
