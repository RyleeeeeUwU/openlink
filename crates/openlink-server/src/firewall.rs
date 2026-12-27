//! Windows Firewall and the USB cable: whether it lets the headset in, and the rule that does.
//!
//! The headset's USB network link is a network of its own without a router, which Windows cannot
//! identify and therefore counts as **public**. The rule Windows makes when it asks about a new
//! program covers only the kinds of network ticked in that dialog, and our README used to say
//! "private". On a tester's PC Wi-Fi then worked, as the LAN was private, while over the cable
//! both ends had the link up and no `Hello` ever arrived, with nothing to show for it on either
//! side.
//!
//! So the Setup page looks at the rules itself and adds one of ours. It is narrow: UDP
//! [`SERVER_PORT`] from link-local IPv6 addresses only, which is all the cable needs
//! ([`crate::usb`]). Others on the same Wi-Fi or switch have such addresses too, so on a public
//! network they can reach the port as well, but nobody beyond it. Naming the adapter would
//! be narrower still, but its name is not fixed (the tester's was "Ethernet 4"). The rule names
//! the port instead of the program, so that it outlives a move to a newer release's folder.
//!
//! The rules are read from the registry, where the firewall keeps them as text (the format is
//! [MS-GPFAS] 2.2.2.19): that needs no administrator rights and is quick enough to repeat every
//! few seconds, and `netsh`'s output is translated. Changing them is left to Windows' own tools,
//! run elevated ([`crate::elevate`]).

// The rules' logic is plain text handling, so it is tested everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

use openlink_protocol::SERVER_PORT;

/// Whether the headset gets through over the cable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Firewall {
    Ready,
    /// No rule lets it in, which on Windows means that it is kept out.
    Closed,
    /// Rules keep OpenLink out: Windows makes these when its question is cancelled. They win over
    /// any rule that allows.
    Blocked,
    /// "Block all incoming connections, including those in the list of allowed apps" is on for
    /// public networks. No rule helps against that.
    BlocksAll,
}

/// What decides about a connection, as read from Windows.
#[derive(Debug, Default)]
struct Policy {
    /// The firewall is on for public networks.
    on: bool,
    /// ...and set to ignore all rules that allow.
    no_exceptions: bool,
    rules: Vec<Rule>,
}

/// An active inbound rule that decides about the headset's datagrams on a public network.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    /// The firewall's name for it, which unlike the displayed one is unique.
    id: String,
    allow: bool,
    /// It names this program, rather than our port for all programs.
    ours: bool,
}

impl Rule {
    /// Reads a rule's text, e.g. `v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|Profile=Private|
    /// App=C:\…\openlink.exe|Name=openlink.exe|`. `None` if it says nothing about the headset's
    /// datagrams: UDP to [`SERVER_PORT`] of `exe` from a link-local address on a public network.
    fn parse(id: &str, text: &str, exe: &str) -> Option<Self> {
        let (mut allow, mut active, mut inbound) = (None, false, false);
        let mut app: Option<&str> = None;
        // Without a field, a rule applies to all there is of it.
        let (mut profile, mut port, mut remote) = (Match::Any, Match::Any, Match::Any);
        for field in text.split('|') {
            let Some((key, value)) = field.split_once('=') else { continue };
            let is = |s: &str| value.eq_ignore_ascii_case(s);
            match key.to_ascii_lowercase().as_str() {
                "action" if is("Allow") => allow = Some(true),
                "action" if is("Block") => allow = Some(false),
                "active" => active = is("TRUE"),
                "dir" => inbound = is("In"),
                "protocol" if !is("17") => return None,
                "profile" => profile.add(is("Public")),
                "app" => app = Some(value),
                "lport" | "lport2_10" => port.add(has_port(value)),
                // Ports by keyword (RPC, Teredo…): never ours.
                k if k.starts_with("lport") => port.add(false),
                "ra6" | "ra62" => remote.add(is("LocalSubnet") || value.to_ascii_lowercase().starts_with("fe80:")),
                "ra4" | "ra42" => remote.add(false),
                // For one service, a Store app, certain users or computers, one adapter or
                // address: such a rule is not about us, or not certain to be.
                "svc" | "apppkgid" | "if" | "iftype" | "la4" | "la6" | "nnm" | "rmauth" | "ruauth" => return None,
                k if ["rport", "luauth", "security", "ttk"].iter().any(|p| k.starts_with(p)) => return None,
                _ => {}
            }
        }
        let ours = app.is_some_and(|a| same_program(a, exe));
        // Rules without a program are many, and most are for Store apps or other things that a
        // newer Windows may describe in ways unknown here. Only one naming our port is believed.
        let about_us = ours || (app.is_none() && port == Match::Yes);
        let matches = [profile, port, remote].iter().all(|m| *m != Match::No);
        (active && inbound && about_us && matches).then_some(())?;
        Some(Self { id: id.into(), allow: allow?, ours })
    }
}

/// Whether one of a repeatable field's values is ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    /// The field is not there.
    Any,
    No,
    Yes,
}

impl Match {
    fn add(&mut self, matches: bool) {
        if matches {
            *self = Match::Yes;
        } else if *self == Match::Any {
            *self = Match::No;
        }
    }
}

/// Whether [`SERVER_PORT`] is in a port field's value: `9757` or `9000-9999`.
fn has_port(value: &str) -> bool {
    let (from, to) = value.split_once('-').unwrap_or((value, value));
    match (from.trim().parse::<u16>(), to.trim().parse::<u16>()) {
        (Ok(from), Ok(to)) => (from..=to).contains(&SERVER_PORT),
        _ => false,
    }
}

/// Windows' paths ignore case, and the firewall stores them in lower case in part.
fn same_program(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl Policy {
    fn verdict(&self) -> Firewall {
        if !self.on {
            Firewall::Ready
        } else if self.no_exceptions {
            Firewall::BlocksAll
        } else if self.rules.iter().any(|r| !r.allow) {
            Firewall::Blocked
        } else if self.rules.iter().any(|r| r.allow) {
            Firewall::Ready
        } else {
            Firewall::Closed
        }
    }
}

/// Elsewhere there is nothing to check: Linux distributions that come with a firewall each have
/// another one.
#[cfg(not(windows))]
pub fn check() -> Firewall {
    Firewall::Ready
}

#[cfg(windows)]
pub use windows_firewall::{allow_elevated, allow_main, check, ALLOW_FLAG};

#[cfg(windows)]
mod windows_firewall {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;
    use windows::core::{HSTRING, PWSTR};
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD,
    };

    /// The command-line flag the elevated helper runs with, followed by the file it reports to.
    pub const ALLOW_FLAG: &str = "--allow-usb-firewall";
    /// As it shows in Windows' list of rules.
    const RULE_NAME: &str = "OpenLink USB cable";

    /// The firewall's own settings and rules.
    const LOCAL: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
    /// Those an administrator set for the whole organisation, which apply as well.
    const GROUP_POLICY: &str = r"SOFTWARE\Policies\Microsoft\WindowsFirewall";

    pub fn check() -> Firewall {
        read().verdict()
    }

    fn read() -> Policy {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        // A group policy's setting overrules the local one.
        let setting = |name: &str| {
            [GROUP_POLICY, LOCAL].iter().find_map(|root| dword(&format!(r"{root}\PublicProfile"), name))
        };
        Policy {
            // On unless it says otherwise.
            on: setting("EnableFirewall") != Some(0),
            no_exceptions: setting("DoNotAllowExceptions").is_some_and(|v| v != 0),
            rules: [LOCAL, GROUP_POLICY]
                .iter()
                .flat_map(|root| strings(&format!(r"{root}\FirewallRules")))
                .filter_map(|(id, text)| Rule::parse(&id, &text, &exe))
                .collect(),
        }
    }

    fn dword(key: &str, name: &str) -> Option<u32> {
        let mut value = 0u32;
        let mut size = size_of::<u32>() as u32;
        // SAFETY: valid strings, and a buffer of the size given.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &HSTRING::from(key),
                &HSTRING::from(name),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        (r == ERROR_SUCCESS).then_some(value)
    }

    /// All values of a key as names and texts. Empty if there is no such key.
    fn strings(key: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let mut handle = HKEY::default();
        // SAFETY: a valid string and out parameter; the key is closed below.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(key), None, KEY_READ, &mut handle) } != ERROR_SUCCESS {
            return found;
        }
        // The longest name a value can have, and far more than any rule's text takes.
        let mut name = vec![0u16; 16384];
        let mut data = vec![0u16; 32768];
        for index in 0.. {
            let mut name_len = name.len() as u32;
            let mut data_bytes = (data.len() * 2) as u32;
            // SAFETY: both buffers are as long as their lengths say.
            let r = unsafe {
                RegEnumValueW(
                    handle,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    Some(data.as_mut_ptr().cast()),
                    Some(&mut data_bytes),
                )
            };
            if r == ERROR_MORE_DATA {
                continue;
            }
            if r != ERROR_SUCCESS {
                break;
            }
            let text = String::from_utf16_lossy(&data[..data_bytes as usize / 2]);
            found.push((
                String::from_utf16_lossy(&name[..name_len as usize]),
                text.trim_end_matches('\0').to_string(),
            ));
        }
        // SAFETY: opened above.
        let _ = unsafe { RegCloseKey(handle) };
        found
    }

    /// Runs this executable elevated (Windows asks for consent) to [`allow`] the headset in, and
    /// waits for it.
    pub fn allow_elevated() -> Result<String, String> {
        crate::elevate::run(ALLOW_FLAG, "change the firewall")
    }

    /// The elevated helper. Returns the process's exit code.
    pub fn allow_main(report: Option<&Path>) -> i32 {
        crate::elevate::report("firewall", allow(), report)
    }

    /// Adds our rule, and turns off those that block OpenLink. Needs administrator rights.
    fn allow() -> Result<String, String> {
        // Turned off, not deleted, so that they can be found and turned on again. Rules for our
        // port that name no program are someone's own doing and stay.
        let blocking: Vec<String> = read().rules.into_iter().filter(|r| r.ours && !r.allow).map(|r| r.id).collect();
        if !blocking.is_empty() {
            disable(&blocking)?;
        }
        let name = format!("name={RULE_NAME}");
        // `netsh` would add a second one of the same name. Fails if there is none.
        let _ = netsh(&["delete", "rule", &name]);
        netsh(&[
            "add",
            "rule",
            &name,
            "description=Lets the headset reach OpenLink over the USB cable",
            "dir=in",
            "action=allow",
            "protocol=UDP",
            &format!("localport={SERVER_PORT}"),
            "remoteip=fe80::/10",
            "profile=any",
        ])?;
        // Look at what came of it: a group policy's rules can still be in the way.
        for _ in 0..10 {
            if check() == Firewall::Ready {
                return Ok("Windows Firewall lets the headset in over the USB cable".into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(match check() {
            Firewall::BlocksAll => "Windows Firewall is set to block all incoming connections on public networks".into(),
            _ => "the rule was added, but another firewall rule still keeps the headset out".into(),
        })
    }

    /// Turns off rules by their unique names, which `netsh` cannot.
    fn disable(ids: &[String]) -> Result<(), String> {
        // The names contain paths, so they go in a variable instead of into the script.
        const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
            $ids = $env:OPENLINK_RULES -split [char]10; \
            Get-NetFirewallRule -PolicyStore PersistentStore | Where-Object { $ids -contains $_.Name } | Disable-NetFirewallRule";
        let mut cmd = Command::new(system32(r"WindowsPowerShell\v1.0\powershell.exe"));
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]).env("OPENLINK_RULES", ids.join("\n"));
        run(cmd).map_err(|e| format!("cannot turn off the rules that block OpenLink: {e}"))
    }

    fn netsh(args: &[&str]) -> Result<(), String> {
        let mut cmd = Command::new(system32("netsh.exe"));
        cmd.args(["advfirewall", "firewall"]).args(args);
        run(cmd).map_err(|e| format!("cannot add the firewall rule: {e}"))
    }

    /// By its full path: a bare name would first be looked for beside openlink.exe, usually in the
    /// Downloads folder, and this runs as administrator.
    fn system32(program: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        root.join("System32").join(program)
    }

    fn run(mut cmd: Command) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = cmd.creation_flags(CREATE_NO_WINDOW).output().map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        Err(match text.trim() {
            "" => out.status.to_string(),
            t => t.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Users\Tester\Downloads\openlink-0.3.0\openlink.exe";

    fn verdict(rules: &[&str]) -> Firewall {
        let rules = rules.iter().filter_map(|r| Rule::parse("id", r, EXE)).collect();
        Policy { on: true, no_exceptions: false, rules }.verdict()
    }

    /// The rule Windows makes from its dialog, for the kinds of network ticked there.
    fn from_dialog(action: &str, profiles: &str) -> String {
        format!(
            r"v2.32|Action={action}|Active=TRUE|Dir=In|Protocol=17|{profiles}App=C:\users\tester\downloads\openlink-0.3.0\openlink.exe|Name=openlink.exe|Desc=openlink.exe|Defer=User|"
        )
    }

    /// A tester's PC: allowed on private networks only, so Wi-Fi worked and the cable did not.
    #[test]
    fn a_private_rule_does_not_cover_the_cable() {
        assert_eq!(verdict(&[]), Firewall::Closed);
        assert_eq!(verdict(&[&from_dialog("Allow", "Profile=Private|")]), Firewall::Closed);
        assert_eq!(verdict(&[&from_dialog("Allow", "Profile=Private|Profile=Public|")]), Firewall::Ready);
        // No profile means all of them.
        assert_eq!(verdict(&[&from_dialog("Allow", "")]), Firewall::Ready);
    }

    #[test]
    fn our_own_rule_is_enough() {
        for remote in ["RA6=fe80::/10|", "RA6=fe80::/ffc0::|", "RA4=LocalSubnet|RA6=LocalSubnet|", "RA42=LocalSubnet|RA62=LocalSubnet|", ""] {
            let rule = format!("v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=9757|{remote}Name=OpenLink USB cable|");
            assert_eq!(verdict(&[&rule]), Firewall::Ready, "{remote}");
            assert_eq!(verdict(&[&rule.replace("TRUE", "FALSE")]), Firewall::Closed);
            assert_eq!(verdict(&[&rule.replace("Dir=In", "Dir=Out")]), Firewall::Closed);
            assert_eq!(verdict(&[&rule.replace("Protocol=17", "Protocol=6")]), Firewall::Closed);
            assert_eq!(verdict(&[&rule.replace("9757", "9758")]), Firewall::Closed);
        }
    }

    #[test]
    fn a_blocking_rule_wins() {
        let allowed = from_dialog("Allow", "Profile=Private|Profile=Public|");
        assert_eq!(verdict(&[&allowed, &from_dialog("Block", "Profile=Public|")]), Firewall::Blocked);
        // One for the other kind of network does not matter here.
        assert_eq!(verdict(&[&allowed, &from_dialog("Block", "Profile=Private|")]), Firewall::Ready);
    }

    #[test]
    fn rules_about_something_else_do_not_count() {
        for rule in [
            // A Store app's, which names no program.
            "v2.32|Action=Allow|Active=TRUE|Dir=In|Name=Some app|AppPkgId=S-1-15-2-1|",
            "v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=9757|Svc=dnscache|Name=Service|",
            r"v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|App=C:\Program Files\other.exe|Name=openlink.exe|",
            // Everything, for everyone: too good to be believed (see `Rule::parse`).
            "v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|Name=All|",
            "v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=9757|RA4=LocalSubnet|Name=IPv4 only|",
            "v2.32|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=RPC|Name=Keyword|",
            "",
            "nonsense",
        ] {
            assert_eq!(verdict(&[rule]), Firewall::Closed, "{rule}");
        }
    }

    #[test]
    fn port_ranges() {
        assert!(has_port("9757") && has_port("9000-9999") && has_port("0-65535"));
        assert!(!has_port("9758") && !has_port("9758-9999") && !has_port("RPC") && !has_port(""));
    }

    #[test]
    fn the_firewalls_own_switches() {
        let rules = vec![Rule { id: String::new(), allow: true, ours: true }];
        let all = Policy { on: true, no_exceptions: true, rules };
        assert_eq!(all.verdict(), Firewall::BlocksAll);
        assert_eq!(Policy::default().verdict(), Firewall::Ready, "the firewall is off");
    }
}
