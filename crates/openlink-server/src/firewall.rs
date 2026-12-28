//! Whether Windows Firewall lets the headset in, and making it.
//!
//! Windows asks once, when OpenLink first listens, and most people allow private networks only or
//! close the question. The headset's USB network link is an unidentified network, which Windows
//! treats as public, so Wi-Fi then works and the cable does not; closing the question even leaves
//! rules that *block* OpenLink, which win over any that allow. Nothing arrives in either case and no
//! error is reported, so the rules are read ([`check`], no special rights needed) and the window
//! offers to correct them ([`allow`], run elevated).
//!
//! The rule added is as narrow as the job allows: this executable, OpenLink's UDP port, and only
//! from the local network and the cable's link-local addresses. "Block all incoming connections" is
//! a deliberate choice that rules cannot override; the window only says where it is.

/// What keeps the headset out.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Firewall {
    /// Nothing (or the rules cannot be read).
    Open,
    /// No rule lets it in on the networks it comes from.
    Closed,
    /// A rule blocks OpenLink.
    Blocked,
    /// Windows is set to block all incoming connections.
    BlocksAll,
}

/// The command-line flag the elevated helper runs with, followed by the file it reports to.
#[cfg(windows)]
pub const ALLOW_FLAG: &str = "--allow-firewall";

/// An enabled rule for incoming UDP, as far as it matters here.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone)]
struct Rule {
    /// The program it is for; empty for any.
    app: String,
    /// "*", or ports and ranges separated by commas.
    ports: String,
    /// "*", or addresses, networks and keywords separated by commas.
    remote: String,
    /// The kinds of network it applies to, as `NET_FW_PROFILE2_…` bits.
    profiles: i32,
    allow: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Rule {
    /// Whether it decides about OpenLink's port.
    ///
    /// One for any program counts only if it names the port: Store apps' and services' rules look
    /// like rules for every program and port here, but apply to that app or service only.
    fn is_ours(&self, exe: &str, port: u16) -> bool {
        if self.app.is_empty() {
            self.ports != "*" && has_port(&self.ports, port)
        } else {
            self.app.eq_ignore_ascii_case(exe) && has_port(&self.ports, port)
        }
    }

    /// Whether it covers a headset on the cable (link-local IPv6) or else on the local network.
    fn covers(&self, cable: bool) -> bool {
        let remote = self.remote.to_lowercase();
        remote.is_empty() || remote == "*" || remote.contains("localsubnet") || (cable && remote.contains("fe80:"))
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn has_port(ports: &str, port: u16) -> bool {
    ports.is_empty()
        || ports.split(',').map(str::trim).any(|p| match p.split_once('-') {
            Some((from, to)) => {
                from.parse().is_ok_and(|f: u16| f <= port) && to.parse().is_ok_and(|t: u16| port <= t)
            }
            None => p == "*" || p.parse() == Ok(port),
        })
}

/// One kind of network (domain, private, public).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct Profile {
    bit: i32,
    /// The firewall is on.
    enabled: bool,
    blocks_all: bool,
    /// What no rule covers is allowed.
    default_allow: bool,
}

/// What the rules mean for a headset on the cable, or else on the local network, which is one of
/// `profiles`. Where the PC is on networks of several kinds, one that is open is enough: which of
/// them the headset is on is not known, and a warning that is wrong would never go away.
#[cfg_attr(not(windows), allow(dead_code))]
fn verdict(rules: &[Rule], exe: &str, port: u16, profiles: &[Profile], cable: bool) -> Firewall {
    let one = |p: &Profile| {
        if !p.enabled {
            return Firewall::Open;
        }
        if p.blocks_all {
            return Firewall::BlocksAll;
        }
        let mut ours = rules.iter().filter(|r| r.profiles & p.bit != 0 && r.is_ours(exe, port) && r.covers(cable));
        if ours.clone().any(|r| !r.allow) {
            Firewall::Blocked
        } else if p.default_allow || ours.any(|r| r.allow) {
            Firewall::Open
        } else {
            Firewall::Closed
        }
    };
    let all: Vec<Firewall> = profiles.iter().map(one).collect();
    if all.contains(&Firewall::Open) {
        return Firewall::Open;
    }
    all.first().copied().unwrap_or(Firewall::Open)
}

#[cfg(windows)]
pub use self::windows::{allow, check};

#[cfg(windows)]
mod windows {
    use super::{verdict, Firewall, Profile, Rule};
    use openlink_protocol::SERVER_PORT;
    use windows::core::{Interface, BSTR};
    use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, NetFwPolicy2, NetFwRule, NET_FW_ACTION_ALLOW, NET_FW_IP_PROTOCOL_ANY,
        NET_FW_IP_PROTOCOL_UDP, NET_FW_PROFILE2_ALL, NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE,
        NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IDispatch, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Variant::VARIANT;

    type WinResult<T> = windows::core::Result<T>;

    const RULE_NAME: &str = "OpenLink headset";

    /// COM on this thread, until dropped.
    struct Com;

    impl Com {
        fn start() -> WinResult<Self> {
            // SAFETY: balanced by the drop.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }?;
            Ok(Self)
        }
    }

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: balances `start`.
            unsafe { CoUninitialize() }
        }
    }

    fn exe() -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot find openlink.exe: {e}"))?;
        Ok(exe.display().to_string())
    }

    /// What the firewall does with a headset on the USB cable, or else on the local network.
    pub fn check(cable: bool) -> Firewall {
        let read = || -> Result<Firewall, String> {
            let exe = exe()?;
            let _com = Com::start().map_err(|e| e.to_string())?;
            read(&exe, cable).map_err(|e| e.to_string())
        };
        read().unwrap_or_else(|e| {
            log::debug!("firewall: cannot read the rules: {e}");
            Firewall::Open
        })
    }

    fn read(exe: &str, cable: bool) -> WinResult<Firewall> {
        // SAFETY: plain COM calls on live interfaces.
        unsafe {
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)?;
            let active = if cable { NET_FW_PROFILE2_PUBLIC.0 } else { policy.CurrentProfileTypes()? };
            let mut profiles = Vec::new();
            for p in [NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PUBLIC] {
                if active & p.0 != 0 {
                    profiles.push(Profile {
                        bit: p.0,
                        enabled: policy.get_FirewallEnabled(p)?.as_bool(),
                        blocks_all: policy.get_BlockAllInboundTraffic(p)?.as_bool(),
                        default_allow: policy.get_DefaultInboundAction(p)? == NET_FW_ACTION_ALLOW,
                    });
                }
            }
            let mut rules = Vec::new();
            for_each_rule(&policy, |_, rule| rules.push(rule.clone()))?;
            Ok(verdict(&rules, exe, SERVER_PORT, &profiles, cable))
        }
    }

    /// Calls `f` on every enabled rule for incoming UDP.
    fn for_each_rule(policy: &INetFwPolicy2, mut f: impl FnMut(&INetFwRule, &Rule)) -> WinResult<()> {
        // SAFETY: plain COM calls on live interfaces; the enumerator fills one local variant at a time.
        unsafe {
            let all: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
            loop {
                let mut item = [VARIANT::default()];
                let mut got = 0;
                all.Next(&mut item, &mut got).ok()?;
                if got == 0 {
                    return Ok(());
                }
                let rule: INetFwRule = IDispatch::try_from(&item[0])?.cast()?;
                // One rule that cannot be read does not matter to the others.
                if let Ok(Some(r)) = describe(&rule) {
                    f(&rule, &r);
                }
            }
        }
    }

    fn describe(rule: &INetFwRule) -> WinResult<Option<Rule>> {
        // SAFETY: plain property reads.
        unsafe {
            let udp = [NET_FW_IP_PROTOCOL_UDP.0, NET_FW_IP_PROTOCOL_ANY.0];
            if rule.Direction()? != NET_FW_RULE_DIR_IN || !rule.Enabled()?.as_bool() || !udp.contains(&rule.Protocol()?) {
                return Ok(None);
            }
            Ok(Some(Rule {
                app: rule.ApplicationName().unwrap_or_default().to_string(),
                ports: rule.LocalPorts().unwrap_or_default().to_string(),
                remote: rule.RemoteAddresses().unwrap_or_default().to_string(),
                profiles: rule.Profiles()?,
                allow: rule.Action()? == NET_FW_ACTION_ALLOW,
            }))
        }
    }

    /// Lets the headset in: adds the rule and switches off those that block OpenLink. (Off, not
    /// deleted, so that it can be undone in Windows' own settings.) Needs administrator rights.
    pub fn allow() -> Result<String, String> {
        let exe = exe()?;
        let _com = Com::start().map_err(|e| format!("COM: {e}"))?;
        let switched_off = change(&exe).map_err(|e| format!("Windows Firewall refused the change: {e}"))?;
        Ok(match switched_off {
            0 => "Windows Firewall now lets the headset in.".into(),
            n => format!("Windows Firewall now lets the headset in ({n} rules that blocked OpenLink switched off)."),
        })
    }

    fn change(exe: &str) -> WinResult<usize> {
        // SAFETY: plain COM calls on live interfaces.
        unsafe {
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)?;
            let mut blocking = Vec::new();
            for_each_rule(&policy, |rule, r| {
                // Only those for this program; one the user made for the port is not ours to touch.
                if !r.allow && !r.app.is_empty() && r.is_ours(exe, SERVER_PORT) {
                    blocking.push(rule.clone());
                }
            })?;
            for rule in &blocking {
                rule.SetEnabled(VARIANT_FALSE)?;
            }
            let rules = policy.Rules()?;
            // From an earlier folder of OpenLink's, if there is one.
            let _ = rules.Remove(&BSTR::from(RULE_NAME));
            let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_ALL)?;
            rule.SetName(&BSTR::from(RULE_NAME))?;
            rule.SetDescription(&BSTR::from("Lets the headset reach OpenLink over the USB cable and the local network."))?;
            rule.SetApplicationName(&BSTR::from(exe))?;
            // The protocol first: only UDP and TCP have ports.
            rule.SetProtocol(NET_FW_IP_PROTOCOL_UDP.0)?;
            rule.SetLocalPorts(&BSTR::from(SERVER_PORT.to_string()))?;
            rule.SetRemoteAddresses(&BSTR::from("LocalSubnet,fe80::/10"))?;
            rule.SetDirection(NET_FW_RULE_DIR_IN)?;
            rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
            rule.SetAction(NET_FW_ACTION_ALLOW)?;
            rule.SetEnabled(VARIANT_TRUE)?;
            rules.Add(&rule)?;
            Ok(blocking.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\OpenLink\openlink.exe";
    const PRIVATE: Profile = Profile { bit: 2, enabled: true, blocks_all: false, default_allow: false };
    const PUBLIC: Profile = Profile { bit: 4, ..PRIVATE };

    fn rule(app: &str, ports: &str, remote: &str, profiles: i32, allow: bool) -> Rule {
        Rule { app: app.into(), ports: ports.into(), remote: remote.into(), profiles, allow }
    }

    fn cable(rules: &[Rule]) -> Firewall {
        verdict(rules, EXE, 9757, &[PUBLIC], true)
    }

    #[test]
    fn allowed_on_private_networks_only_keeps_the_cable_out() {
        // A tester's PC.
        let rules = [rule(r"c:\openlink\OpenLink.exe", "*", "*", PRIVATE.bit, true)];
        assert_eq!(cable(&rules), Firewall::Closed);
        assert_eq!(verdict(&rules, EXE, 9757, &[PRIVATE], false), Firewall::Open);
        assert_eq!(verdict(&rules, EXE, 9757, &[PUBLIC], false), Firewall::Closed);
        assert_eq!(verdict(&rules, EXE, 9757, &[PRIVATE, PUBLIC], false), Firewall::Open, "either may be the one");
    }

    #[test]
    fn a_blocking_rule_wins() {
        let ours = rule(EXE, "9757", "LocalSubnet,fe80::/10", i32::MAX, true);
        assert_eq!(cable(std::slice::from_ref(&ours)), Firewall::Open);
        assert_eq!(cable(&[ours.clone(), rule(EXE, "*", "*", PUBLIC.bit, false)]), Firewall::Blocked);
        assert_eq!(cable(&[ours.clone(), rule(EXE, "*", "*", PRIVATE.bit, false)]), Firewall::Open);
        assert_eq!(cable(&[ours, rule(r"C:\other.exe", "*", "*", PUBLIC.bit, false)]), Firewall::Open);
    }

    #[test]
    fn rules_for_every_program_have_to_name_the_port() {
        // The README's command, which opens the cable only.
        let readme = [rule("", "9757", "fe80::/10", i32::MAX, true)];
        assert_eq!(cable(&readme), Firewall::Open);
        assert_eq!(verdict(&readme, EXE, 9757, &[PRIVATE], false), Firewall::Closed);
        // A Store app's.
        assert_eq!(cable(&[rule("", "*", "*", i32::MAX, true)]), Firewall::Closed);
        assert!(has_port("80, 9000-9999", 9757) && !has_port("80,9758-9999", 9757) && !has_port("RPC", 9757));
    }

    #[test]
    fn follows_the_firewalls_own_settings() {
        let state = |p: Profile| verdict(&[], EXE, 9757, &[p], true);
        assert_eq!(state(PUBLIC), Firewall::Closed);
        assert_eq!(state(Profile { enabled: false, ..PUBLIC }), Firewall::Open);
        assert_eq!(state(Profile { default_allow: true, ..PUBLIC }), Firewall::Open);
        assert_eq!(state(Profile { blocks_all: true, ..PUBLIC }), Firewall::BlocksAll);
        assert_eq!(verdict(&[], EXE, 9757, &[], false), Firewall::Open, "no network at all");
    }
}
