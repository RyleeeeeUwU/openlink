//! What Windows has to say: Steam's folders, the event logs, dxdiag and the tools that
//! describe GPUs, audio devices and the network.

use super::{unix_secs, utc_iso, Cmd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Steam's folder, from where Steam says it is (`reg query` rather than the registry API:
/// this runs once per capture and needs no unsafe code).
fn steam_root() -> Option<PathBuf> {
    let mut cmd = Command::new("reg");
    cmd.args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"]);
    no_window(&mut cmd);
    let from_registry = cmd.output().ok().and_then(|out| {
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.lines().find_map(|l| l.split_once("REG_SZ").map(|(_, v)| PathBuf::from(v.trim())))
    });
    from_registry
        .into_iter()
        .chain(std::env::var_os("ProgramFiles(x86)").map(|p| PathBuf::from(p).join("Steam")))
        .find(|p| p.is_dir())
}

pub fn steam_roots() -> Vec<PathBuf> {
    steam_root().into_iter().collect()
}

fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

pub fn log_dirs() -> Vec<(PathBuf, &'static str)> {
    steam_root().map(|r| (r.join("logs"), "steam-logs")).into_iter().filter(|(d, _)| d.is_dir()).collect()
}

/// Steam's crash reporter's (SteamVR's processes included), and Windows Error Reporting's
/// local dumps (only kept when enabled in the registry, but cheap to look at).
pub fn dump_dirs() -> Vec<(PathBuf, &'static str)> {
    let mut dirs = Vec::new();
    if let Some(r) = steam_root() {
        dirs.push((r.join("dumps"), "steam"));
    }
    if let Some(local) = dirs::data_local_dir() {
        dirs.push((local.join("CrashDumps"), "windows"));
    }
    dirs
}

pub fn settings_files() -> Vec<(PathBuf, &'static str)> {
    let mut files = Vec::new();
    if let Some(root) = steam_root() {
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
    let p = dirs::data_local_dir()?.join("openvr").join("openvrpaths.vrpath");
    p.is_file().then_some(p)
}

fn powershell(file: &str, script: &str) -> Cmd {
    Cmd::new(
        file,
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", &format!("& {{ {script} }} | Out-String -Width 300")],
    )
    .timeout(Duration::from_secs(60))
}

/// Events of `log` since `since` as text, oldest first.
fn events(file: &str, log: &str, since: &str) -> Cmd {
    let query = format!("*[System[TimeCreated[@SystemTime>='{since}']]]");
    Cmd::new(file, "wevtutil", &["qe", log, &format!("/q:{query}"), "/f:text", "/rd:false"]).timeout(Duration::from_secs(60))
}

/// The last week's events of `log` that match `filter` (more conditions of an event query), as
/// text, newest first. For what happened before gathering started: testers press the button
/// after a crash, and by then OpenLink's own log of it is gone with the process.
fn past_events(file: &str, log: &str, providers: &[&str], filter: &str) -> Cmd {
    const WEEK_MS: u64 = 7 * 24 * 3600 * 1000;
    let providers = providers.iter().map(|p| format!("@Name='{p}'")).collect::<Vec<_>>().join(" or ");
    let query = format!("*[System[Provider[{providers}] and TimeCreated[timediff(@SystemTime) <= {WEEK_MS}]]{filter}]");
    Cmd::new(file, "wevtutil", &["qe", log, &format!("/q:{query}"), "/f:text", "/rd:true", "/c:50"])
        .timeout(Duration::from_secs(60))
}

pub fn commands(since: SystemTime, dir: &Path) -> Vec<Cmd> {
    let since = utc_iso(unix_secs(since).saturating_sub(2)).replace('Z', ".000Z");
    let dxdiag = dir.join("dxdiag.txt");
    vec![
        // What happened meanwhile: application crashes (vrserver, vrcompositor, OpenLink) are
        // "Application Error" events; driver resets (TDR) and Wi-Fi drops are in System.
        events("events-application", "Application", &since),
        events("events-system", "System", &since),
        events("events-wlan", "Microsoft-Windows-WLAN-AutoConfig/Operational", &since),
        events("events-audio", "Microsoft-Windows-Audio/Operational", &since),
        // Crashes of OpenLink and SteamVR before that (no other program's: those are not our
        // business), and the graphics drivers' errors, which can be what ended them.
        past_events(
            "past-crashes",
            "Application",
            &["Application Error", "Application Hang", "Windows Error Reporting"],
            " and EventData[Data='openlink.exe' or Data='vrserver.exe' or Data='vrcompositor.exe']",
        ),
        past_events("past-gpu-errors", "System", &["nvlddmkm", "amdwddmg", "amdkmdag", "Display"], ""),
        // dxdiag writes its own file and takes a while.
        Cmd {
            file: None,
            program: "dxdiag".into(),
            args: vec!["/whql:off".into(), "/t".into(), dxdiag.into_os_string()],
            timeout: Duration::from_secs(120),
        },
        // The machine.
        Cmd::new("systeminfo", "systeminfo", &[]).timeout(Duration::from_secs(60)),
        powershell("gpus", "Get-CimInstance Win32_VideoController | Format-List *"),
        powershell("cpu", "Get-CimInstance Win32_Processor | Format-List Name,NumberOfCores,NumberOfLogicalProcessors,MaxClockSpeed,CurrentClockSpeed,LoadPercentage"),
        powershell("displays", "Get-CimInstance -Namespace root\\wmi WmiMonitorBasicDisplayParams | Format-List *"),
        powershell(
            "gpu-preferences",
            "Get-ItemProperty 'HKCU:\\Software\\Microsoft\\DirectX\\UserGpuPreferences' -ErrorAction SilentlyContinue | Format-List *; \
             Get-ItemProperty 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers' -ErrorAction SilentlyContinue | Format-List HwSchMode,TdrDelay,TdrLevel",
        ),
        Cmd::new("nvidia-smi", "nvidia-smi", &["-q"]),
        powershell("power-plan", "powercfg /getactivescheme"),
        // Audio devices (Steam Streaming Speakers / Microphone).
        powershell("audio-devices", "Get-PnpDevice -Class AudioEndpoint,Media -ErrorAction SilentlyContinue | Sort-Object Class,FriendlyName | Format-Table -AutoSize Status,Class,FriendlyName,InstanceId"),
        powershell("audio-drivers", "pnputil /enum-drivers /class Media"),
        // Network: adapters, Wi-Fi link and hotspot support, firewall, OpenLink's ports.
        Cmd::new("ipconfig", "ipconfig", &["/all"]),
        Cmd::new("routes", "route", &["print"]),
        powershell("network-adapters", "Get-NetAdapter | Format-List Name,InterfaceDescription,Status,LinkSpeed,MediaType,PhysicalMediaType,DriverVersion,DriverDate,MacAddress"),
        powershell("network-advanced", "Get-NetAdapter -Physical | Get-NetAdapterAdvancedProperty -ErrorAction SilentlyContinue | Format-Table -AutoSize Name,DisplayName,DisplayValue"),
        powershell("network-profiles", "Get-NetConnectionProfile | Format-List *"),
        Cmd::new("wlan-interfaces", "netsh", &["wlan", "show", "interfaces"]),
        Cmd::new("wlan-drivers", "netsh", &["wlan", "show", "drivers"]),
        Cmd::new("wlan-networks", "netsh", &["wlan", "show", "networks", "mode=bssid"]),
        powershell("firewall-profiles", "Get-NetFirewallProfile | Format-List Name,Enabled,DefaultInboundAction,DefaultOutboundAction"),
        powershell(
            "firewall-rules",
            "Get-NetFirewallRule -Enabled True | Where-Object { $_.DisplayName -match 'openlink|steam|vr' } | \
             ForEach-Object { $r = $_; $a = $r | Get-NetFirewallApplicationFilter; $p = $r | Get-NetFirewallPortFilter; \
             [pscustomobject]@{Name=$r.DisplayName; Direction=$r.Direction; Action=$r.Action; Profile=$r.Profile; Program=$a.Program; Protocol=$p.Protocol; LocalPort=$p.LocalPort} } | Format-List",
        ),
        Cmd::new("sockets", "netstat", &["-ano"]),
        // Third-party security software that filters network traffic.
        powershell("antivirus", "Get-CimInstance -Namespace root/SecurityCenter2 -ClassName AntivirusProduct -ErrorAction SilentlyContinue | Format-List displayName,productState"),
        // Processes.
        Cmd::new("processes", "tasklist", &["/v"]).timeout(Duration::from_secs(60)),
        powershell("processes-cpu", "Get-Process | Sort-Object CPU -Descending | Select-Object -First 60 Id,ProcessName,CPU,WorkingSet64,StartTime,Path | Format-Table -AutoSize"),
        powershell("os", "Get-CimInstance Win32_OperatingSystem | Format-List Caption,Version,BuildNumber,OSArchitecture,LastBootUpTime,FreePhysicalMemory,TotalVisibleMemorySize"),
    ]
}

pub fn extra(_dir: &Path, _since: SystemTime, _notes: &mut Vec<String>) {}

pub fn show_in_folder(path: &Path) {
    let mut cmd = Command::new("explorer");
    // explorer wants "/select," and the path as one argument, which Rust would quote apart.
    use std::os::windows::process::CommandExt;
    cmd.raw_arg(format!("/select,\"{}\"", path.display()));
    let _ = cmd.spawn();
}
