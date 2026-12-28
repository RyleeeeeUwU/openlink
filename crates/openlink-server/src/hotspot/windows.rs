//! Windows: the Mobile Hotspot, through `NetworkOperatorTetheringManager`.
//!
//! The Mobile Hotspot runs on Wi-Fi Direct (the "Microsoft Wi-Fi Direct Virtual Adapter" beside
//! the card), so it needs no "hosted network" support from the card's driver, and Windows gives
//! the headset an address (192.168.137.0/24 by default) and shares the PC's connection with it.
//! A tethering manager is made for a connection profile, the network it shares (the public
//! side); with a target adapter it hosts on that card (the private side), which is how the
//! card is chosen. Windows insists on a profile to share, so a PC with no network connection
//! at all cannot host one.
//!
//! Windows 11 24H2 and later take a configuration for this session only
//! (`NetworkOperatorTetheringSessionAccessPointConfiguration`), which also sets the band, WPA3
//! and "tethering over station" (the hotspot gets priority over the card's own connection to a
//! router, when it has both). Earlier versions only have the hotspot's saved settings, the
//! ones in Settings > Network > Mobile hotspot; those are overwritten while OpenLink's runs and
//! put back when it stops (they are kept in the marker file meanwhile, so a crash does not
//! lose them).
//!
//! Windows also turns the hotspot off after five minutes without clients; OpenLink's must
//! stay up while the headset is off its head, so that timeout is disabled while it runs and
//! enabled again after, if it was on.

use super::{append_marker, marker_value, Adapter, Config, Subnet, SSID};
use crate::config::HotspotBand;
use std::net::Ipv4Addr;
use windows::core::{GUID, HSTRING};
use windows::Devices::WiFi::WiFiAdapter;
use windows::Networking::Connectivity::{ConnectionProfile, NetworkAdapter, NetworkConnectivityLevel, NetworkInformation};
use windows::Networking::NetworkOperators::{
    NetworkOperatorTetheringAccessPointConfiguration, NetworkOperatorTetheringManager,
    NetworkOperatorTetheringOperationResult, NetworkOperatorTetheringSessionAccessPointConfiguration,
    TetheringCapability, TetheringOperationStatus, TetheringOperationalState, TetheringWiFiAuthenticationKind,
    TetheringWiFiBand, TetheringWiFiPerformancePriority,
};

pub fn thread_init() {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    // SAFETY: plain call; WinRT needs the thread in an apartment.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

pub fn band_supported(_band: HotspotBand) -> bool {
    // Whether the card can is only known once it is asked (`IsBandSupported`).
    true
}

pub fn install_exit_handler() {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    /// Ctrl+C, Ctrl+Break, closing the console, logoff, shutdown: stop the hotspot, then let
    /// the default handler end the process.
    unsafe extern "system" fn handler(_ctrl: u32) -> windows::core::BOOL {
        super::request_exit_and_wait();
        false.into()
    }
    // SAFETY: the handler is a plain function that lives for the whole process.
    if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(handler), true) } {
        log::warn!("hotspot: cannot watch for Ctrl+C: {e}");
    }
}

/// The default console handler ends the process once [`install_exit_handler`]'s returns.
pub fn after_exit_request() {}

/// The physical wireless cards (the Wi-Fi Direct virtual adapters beside them are not ones to
/// pick), as "Wi-Fi (Intel(R) Wi-Fi 6E AX211 160MHz)".
pub fn adapters() -> Result<Vec<Adapter>, String> {
    Ok(ip_adapters()
        .into_iter()
        .filter(|a| a.wireless && !a.description.contains("Virtual Adapter"))
        .map(|a| Adapter { name: format!("{} ({})", a.friendly_name, a.description), id: a.id })
        .collect())
}

pub struct Hotspot {
    manager: NetworkOperatorTetheringManager,
    /// The saved Mobile Hotspot settings this replaced (Windows before 24H2), to put back.
    replaced: Option<Saved>,
    /// The no-clients timeout was on and has been turned off.
    timeout_disabled: bool,
}

/// The Mobile Hotspot's saved settings.
struct Saved {
    ssid: String,
    passphrase: String,
    band: Option<TetheringWiFiBand>,
}

impl Hotspot {
    pub fn start(cfg: &Config) -> Result<Self, String> {
        let profile = shared_profile()?;
        match NetworkOperatorTetheringManager::GetTetheringCapabilityFromConnectionProfile(&profile) {
            Ok(TetheringCapability::Enabled) => {}
            Ok(c) => return Err(capability_text(c)),
            Err(e) => return Err(format!("Windows cannot host a hotspot here: {}", e.message())),
        }
        let manager = manager(&profile, &cfg.adapter.id)?;
        if manager.TetheringOperationalState().ok() == Some(TetheringOperationalState::On) {
            log::info!("hotspot: turning off the Mobile Hotspot that was on, to start OpenLink's");
            let _ = manager.StopTetheringAsync().and_then(|op| op.join());
        }
        let mut this = Self { manager, replaced: None, timeout_disabled: false };
        if NetworkOperatorTetheringManager::IsNoConnectionsTimeoutEnabled().unwrap_or(false) {
            match NetworkOperatorTetheringManager::DisableNoConnectionsTimeout() {
                Ok(()) => {
                    this.timeout_disabled = true;
                    append_marker("timeout=1\n");
                }
                Err(e) => log::warn!(
                    "hotspot: cannot disable Windows' timeout (it turns the hotspot off after 5 \
                     minutes without the headset): {}",
                    e.message()
                ),
            }
        }
        match this.start_tethering(cfg) {
            Ok(()) => Ok(this),
            Err(e) => {
                this.stop();
                Err(e)
            }
        }
    }

    fn start_tethering(&mut self, cfg: &Config) -> Result<(), String> {
        let band = match cfg.band {
            HotspotBand::FiveGHz => TetheringWiFiBand::FiveGigahertz,
            HotspotBand::SixGHz => TetheringWiFiBand::SixGigahertz,
        };
        // 6 GHz is WPA3 only, by the standard. 5 GHz stays on WPA2, which every Quest joins.
        let auth = match cfg.band {
            HotspotBand::FiveGHz => TetheringWiFiAuthenticationKind::Wpa2,
            HotspotBand::SixGHz => TetheringWiFiAuthenticationKind::Wpa3,
        };
        // Measured: an Intel AX211 (a 6E card) connected to a router reports 6 GHz unsupported;
        // a card that keeps a router connection can usually host only on that band.
        let unsupported = || {
            format!(
                "Windows says {} cannot host a {} hotspot now (a card also connected to a router \
                 may only host on the router's band; 6 GHz also needs a Wi-Fi 6E card and driver)",
                cfg.adapter.name,
                cfg.band.label()
            )
        };
        let result = match NetworkOperatorTetheringSessionAccessPointConfiguration::new() {
            Ok(c) => {
                c.SetSsid(&HSTRING::from(SSID)).map_err(text)?;
                c.SetPassphrase(&HSTRING::from(&cfg.password)).map_err(text)?;
                if !c.IsBandSupported(band).map_err(text)? {
                    return Err(unsupported());
                }
                c.SetBand(band).map_err(text)?;
                if c.IsAuthenticationKindSupported(auth).unwrap_or(false) {
                    c.SetAuthenticationKind(auth).map_err(text)?;
                }
                // The hotspot first, when the card also keeps the PC's own Wi-Fi connection.
                let _ = c.SetPerformancePriority(TetheringWiFiPerformancePriority::TetheringOverStation);
                self.manager.StartTetheringAsync2(&c).and_then(|op| op.join())
            }
            // Before Windows 11 24H2: through the saved settings.
            Err(_) => {
                let old = self.manager.GetCurrentAccessPointConfiguration().map_err(text)?;
                let saved = Saved {
                    ssid: old.Ssid().map_err(text)?.to_string(),
                    passphrase: old.Passphrase().map_err(text)?.to_string(),
                    band: old.Band().ok(),
                };
                let c = NetworkOperatorTetheringAccessPointConfiguration::new().map_err(text)?;
                c.SetSsid(&HSTRING::from(SSID)).map_err(text)?;
                c.SetPassphrase(&HSTRING::from(&cfg.password)).map_err(text)?;
                match c.IsBandSupported(band) {
                    Ok(true) => c.SetBand(band).map_err(text)?,
                    Ok(false) => return Err(unsupported()),
                    Err(_) => {
                        return Err("this version of Windows cannot choose the hotspot's band; \
                                    Windows 11 can"
                            .into())
                    }
                }
                if c.IsAuthenticationKindSupported(auth).unwrap_or(false) {
                    let _ = c.SetAuthenticationKind(auth);
                }
                append_marker(&format!(
                    "old_ssid={}\nold_passphrase={}\nold_band={}\n",
                    hex(&saved.ssid),
                    hex(&saved.passphrase),
                    saved.band.map_or(-1, |b| b.0)
                ));
                self.replaced = Some(saved);
                self.manager.ConfigureAccessPointAsync(&c).and_then(|op| op.join()).map_err(text)?;
                self.manager.StartTetheringAsync().and_then(|op| op.join())
            }
        };
        operation_result(result.map_err(text)?)
    }

    pub fn check(&mut self) -> Result<(), String> {
        match self.manager.TetheringOperationalState() {
            Ok(TetheringOperationalState::Off) => Err("the hotspot was turned off".into()),
            _ => Ok(()),
        }
    }

    /// The Wi-Fi Direct adapter's network: the hotspot's (192.168.137.0/24 by default).
    pub fn subnet(&self) -> Option<Subnet> {
        ip_adapters()
            .into_iter()
            .filter(|a| a.up && a.description.contains("Wi-Fi Direct Virtual Adapter"))
            .find_map(|a| a.ipv4)
    }

    pub fn stop(self) {
        if let Err(e) = self.manager.StopTetheringAsync().and_then(|op| op.join()) {
            log::warn!("hotspot: cannot stop it: {}", e.message());
        }
        if let Some(saved) = &self.replaced {
            restore(&self.manager, saved);
        }
        if self.timeout_disabled {
            let _ = NetworkOperatorTetheringManager::EnableNoConnectionsTimeout();
        }
    }
}

/// Undoes a hotspot a crashed run left up, from what its marker says.
pub fn cleanup_stale(marker: &str) {
    let manager = match shared_profile().and_then(|p| manager(&p, marker_value(marker, "adapter").unwrap_or(""))) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("hotspot: cannot reach the one left behind: {e}");
            return;
        }
    };
    let _ = manager.StopTetheringAsync().and_then(|op| op.join());
    if let (Some(ssid), Some(passphrase)) = (marker_value(marker, "old_ssid"), marker_value(marker, "old_passphrase")) {
        let band = marker_value(marker, "old_band").and_then(|b| b.parse().ok()).filter(|&b| b >= 0);
        restore(
            &manager,
            &Saved { ssid: unhex(ssid), passphrase: unhex(passphrase), band: band.map(TetheringWiFiBand) },
        );
    }
    if marker_value(marker, "timeout") == Some("1") {
        let _ = NetworkOperatorTetheringManager::EnableNoConnectionsTimeout();
    }
}

fn restore(manager: &NetworkOperatorTetheringManager, saved: &Saved) {
    let r = (|| {
        let c = NetworkOperatorTetheringAccessPointConfiguration::new()?;
        c.SetSsid(&HSTRING::from(&saved.ssid))?;
        c.SetPassphrase(&HSTRING::from(&saved.passphrase))?;
        if let Some(b) = saved.band {
            let _ = c.SetBand(b);
        }
        manager.ConfigureAccessPointAsync(&c)?.join()
    })();
    if let Err(e) = r {
        log::warn!("hotspot: cannot restore the Mobile Hotspot's own settings: {}", e.message());
    }
}

/// The network the hotspot shares: the internet connection, else any connected one (Windows
/// needs one, though the stream itself does not).
fn shared_profile() -> Result<ConnectionProfile, String> {
    if let Ok(p) = NetworkInformation::GetInternetConnectionProfile() {
        return Ok(p);
    }
    NetworkInformation::GetConnectionProfiles()
        .map_err(text)?
        .into_iter()
        .find(|p| p.GetNetworkConnectivityLevel().is_ok_and(|l| l != NetworkConnectivityLevel::None))
        .ok_or_else(|| {
            "Windows only hosts a hotspot while the PC is connected to a network (Ethernet or \
             Wi-Fi), which it shares with the headset"
                .into()
        })
}

/// A tethering manager hosting on the card `adapter_id` (a GUID, as [`adapters`] gives it).
/// With a single card, or when the card has no WinRT adapter object, Windows picks.
fn manager(profile: &ConnectionProfile, adapter_id: &str) -> Result<NetworkOperatorTetheringManager, String> {
    let target = if adapters().map(|a| a.len()).unwrap_or(0) > 1 { winrt_adapter(adapter_id) } else { None };
    match target {
        Some(a) => NetworkOperatorTetheringManager::CreateFromConnectionProfileWithTargetAdapter(profile, &a),
        None => NetworkOperatorTetheringManager::CreateFromConnectionProfile(profile),
    }
    .map_err(|e| format!("Windows cannot host a hotspot here: {}", e.message()))
}

/// The WinRT adapter object for the card `id`.
fn winrt_adapter(id: &str) -> Option<NetworkAdapter> {
    // Desktop apps are allowed; this only makes sure Windows has asked, where it would.
    let _ = WiFiAdapter::RequestAccessAsync().and_then(|op| op.join());
    let all = WiFiAdapter::FindAllAdaptersAsync().and_then(|op| op.join()).ok()?;
    let found = all
        .into_iter()
        .filter_map(|a| a.NetworkAdapter().ok())
        .find(|a| a.NetworkAdapterId().is_ok_and(|g| guid_text(&g).eq_ignore_ascii_case(id)));
    if found.is_none() {
        log::warn!("hotspot: card {id} not found among Windows' Wi-Fi adapters; Windows picks one");
    }
    found
}

fn operation_result(r: NetworkOperatorTetheringOperationResult) -> Result<(), String> {
    let status = r.Status().map_err(text)?;
    if status == TetheringOperationStatus::Success || status == TetheringOperationStatus::AlreadyOn {
        return Ok(());
    }
    let reason = match status {
        TetheringOperationStatus::WiFiDeviceOff => "Wi-Fi is turned off (or the card is in airplane mode)",
        TetheringOperationStatus::RadioRestriction => "the card cannot host a hotspot on this band now (radio restriction)",
        TetheringOperationStatus::BandInterference => {
            "the card's connection to a router is on another band; it can only host on that one \
             while it keeps it (pick the router's band, use another card, or disconnect the card \
             from the router)"
        }
        TetheringOperationStatus::NetworkLimitedConnectivity => "the shared network has limited connectivity",
        TetheringOperationStatus::OperationInProgress => "Windows is still switching the hotspot on or off",
        TetheringOperationStatus::EntitlementCheckFailure | TetheringOperationStatus::EntitlementCheckTimeout => {
            "the network's operator does not allow tethering"
        }
        _ => "Windows did not say why",
    };
    let extra = r.AdditionalErrorMessage().map(|m| m.to_string()).unwrap_or_default();
    Err(if extra.is_empty() { reason.into() } else { format!("{reason} ({extra})") })
}

fn capability_text(c: TetheringCapability) -> String {
    match c {
        TetheringCapability::DisabledByGroupPolicy => "Mobile Hotspot is disabled by group policy".into(),
        TetheringCapability::DisabledByHardwareLimitation => {
            "the wireless card (or its driver) cannot host a hotspot".into()
        }
        TetheringCapability::DisabledBySku => "this edition of Windows has no Mobile Hotspot".into(),
        TetheringCapability::DisabledBySystemCapability => "Mobile Hotspot is not available on this PC".into(),
        _ => "Windows cannot host a hotspot on this connection".into(),
    }
}

fn text(e: windows::core::Error) -> String {
    let m = e.message();
    if m.is_empty() { format!("{e:?}") } else { m }
}

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`, as `IP_ADAPTER_ADDRESSES::AdapterName` spells it.
fn guid_text(g: &GUID) -> String {
    let d = g.data4;
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1, g.data2, g.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    )
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> String {
    let bytes: Vec<u8> = (0..s.len() / 2).filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A network adapter as the IP Helper lists it.
pub(crate) struct IpAdapter {
    /// `{GUID}`.
    id: String,
    pub(crate) friendly_name: String,
    pub(crate) description: String,
    /// `IF_TYPE_…`.
    pub(crate) if_type: u32,
    wireless: bool,
    pub(crate) up: bool,
    ipv4: Option<Subnet>,
}

pub(crate) fn ip_adapters() -> Vec<IpAdapter> {
    use windows::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..3 {
        buf = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer holds `size` bytes, 8-aligned.
        let r = unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC.0), flags, None, Some(buf.as_mut_ptr().cast()), &mut size)
        };
        if r == 0 {
            break;
        }
        if r != ERROR_BUFFER_OVERFLOW.0 {
            return Vec::new();
        }
    }
    let mut out = Vec::new();
    let mut p = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: a linked list the call wrote into `buf`, which outlives the walk.
    unsafe {
        while !p.is_null() {
            let a = &*p;
            let mut ipv4 = None;
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() && ipv4.is_none() {
                let sa = (*u).Address.lpSockaddr;
                if !sa.is_null() && (*sa).sa_family == AF_INET {
                    let sin = &*sa.cast::<SOCKADDR_IN>();
                    let addr = Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                    if !addr.is_link_local() {
                        ipv4 = Some(Subnet { addr, prefix: (*u).OnLinkPrefixLength });
                    }
                }
                u = (*u).Next;
            }
            out.push(IpAdapter {
                id: a.AdapterName.to_string().unwrap_or_default(),
                friendly_name: a.FriendlyName.to_string().unwrap_or_default(),
                description: a.Description.to_string().unwrap_or_default(),
                if_type: a.IfType,
                wireless: a.IfType == IF_TYPE_IEEE80211,
                up: a.OperStatus == IfOperStatusUp,
                ipv4,
            });
            p = a.Next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn hex_round_trip() {
        let s = "Home Wi-Fi ✓\n=";
        assert_eq!(super::unhex(&super::hex(s)), s);
    }
}
