//! Windows: installing the headset's audio devices.
//!
//! Windows cannot create audio devices from user mode, and a driver of our own would need
//! Microsoft's signature. Every SteamVR PC already has a pair of signed virtual audio drivers,
//! though: Steam's own "Steam Streaming Speakers" and "Steam Streaming Microphone" (Remote Play
//! uses them), which come with the Steam client. Each is a root-enumerated device:
//!
//! * **Steam Streaming Speakers**: an output device whose sound goes nowhere. Made the default
//!   output while SteamVR runs, PC sound stops coming from the desk speakers and is streamed to
//!   the headset only, as with a native headset ([`super::windows`] captures the default
//!   output in loopback).
//! * **Steam Streaming Microphone**: an output *and* an input device joined like a cable. The
//!   headset's microphone plays into its output and applications record from its input.
//!
//! Steam adds the devices only when Remote Play first needs them, and they can be removed, so a
//! PC often has the driver packages without a device using them. The packages are in one or both
//! of two places ([`find_inf`]): the Windows driver store, once something installed them, and
//! always the Steam service's own folder, which it unpacks them into. Installing here means
//! creating the device and binding the package to it, as `devcon install` does (Windows adds the
//! package to its driver store on the way), which needs administrator rights: the GUI runs
//! `openlink --install-audio-devices` elevated ([`install_elevated`]), which ends up in
//! [`install`].
//!
//! The SteamVR driver then names both as the headset's audio devices
//! (`Prop_Audio_Default*DeviceId_String`), so SteamVR switches Windows to them while it runs and
//! back afterwards, following its "Audio" settings.

use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PCWSTR, GUID};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList, SetupDiCreateDeviceInfoW,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW,
    SetupDiGetINFClassW, SetupDiSetClassInstallParamsW, SetupDiSetDeviceRegistryPropertyW,
    UpdateDriverForPlugAndPlayDevicesW, CM_DEVNODE_STATUS_FLAGS, CM_PROB, CM_PROB_DISABLED, CR_SUCCESS,
    DICD_GENERATE_ID, DICS_ENABLE, DICS_FLAG_GLOBAL, DIF_PROPERTYCHANGE, DIF_REGISTERDEVICE, DIGCF_ALLCLASSES,
    DIGCF_PRESENT, DN_HAS_PROBLEM, HDEVINFO, INSTALLFLAG_FORCE, SPDRP_HARDWAREID, SP_CLASSINSTALL_HEADER,
    SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};

/// The command-line flag the elevated helper runs with, followed by the file it reports to.
pub const INSTALL_FLAG: &str = "--install-audio-devices";

/// One of Steam's virtual audio drivers.
pub struct Driver {
    /// As the device and its endpoints are named.
    pub name: &'static str,
    /// The package's INF file name, lowercase, as the driver store names its folder.
    inf: &'static str,
    /// The hardware ID the INF matches (`ROOT\…`).
    hardware_id: &'static str,
}

pub const SPEAKERS: Driver = Driver {
    name: "Steam Streaming Speakers",
    inf: "steamstreamingspeakers.inf",
    hardware_id: r"ROOT\SteamStreamingSpeakers",
};
pub const MICROPHONE: Driver = Driver {
    name: "Steam Streaming Microphone",
    inf: "steamstreamingmicrophone.inf",
    hardware_id: r"ROOT\SteamStreamingMicrophone",
};
pub const DRIVERS: [&Driver; 2] = [&SPEAKERS, &MICROPHONE];

/// Runs this executable elevated (Windows asks for consent) to [`install`] the devices, and
/// waits for it. Blocks for as long as the consent dialog and the installation take.
pub fn install_elevated() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find openlink.exe: {e}"))?;
    let report = std::env::temp_dir().join(format!("openlink-audio-install-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let params = HSTRING::from(format!("{INSTALL_FLAG} \"{}\"", report.display()));
    let file = HSTRING::from(exe.as_os_str());
    let verb = HSTRING::from("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        // openlink.exe is a console program: no window for the helper.
        nShow: 0, // SW_HIDE
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call; the process handle it
    // returns is waited on and closed here.
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                "installation cancelled: Windows asks for administrator consent to add audio devices".into()
            } else {
                format!("cannot start the installer: {e}")
            });
        }
        let process = info.hProcess;
        WaitForSingleObject(process, INFINITE);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        let text = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        match (code, text.trim()) {
            (0, t) => Ok(t.to_string()),
            (_, "") => Err(format!("the installer failed (exit code {code})")),
            (_, t) => Err(t.to_string()),
        }
    }
}

/// The elevated helper: installs both devices and writes the outcome to `report` for
/// [`install_elevated`]. Returns the process's exit code.
pub fn install_main(report: Option<&Path>) -> i32 {
    let result = install();
    let (code, text) = match &result {
        Ok(t) => (0, t.clone()),
        Err(e) => (1, e.clone()),
    };
    match &result {
        Ok(t) => log::info!("audio devices: {t}"),
        Err(e) => log::error!("audio devices: {e}"),
    }
    if let Some(p) = report {
        let _ = std::fs::write(p, text);
    }
    code
}

/// Makes sure both devices exist, are enabled and use Steam's driver. Needs administrator
/// rights.
pub fn install() -> Result<String, String> {
    let mut done = Vec::new();
    for d in DRIVERS {
        done.push(install_one(d).map_err(|e| format!("{}: {e}", d.name))?);
    }
    Ok(done.join("; "))
}

fn install_one(d: &Driver) -> Result<String, String> {
    let inf = find_inf(d)?;
    let devices = present_devices(d.hardware_id).map_err(|e| format!("cannot list devices: {e}"))?;
    if let Some(problem) = devices.iter().map(|&(_, p)| p).min_by_key(|p| p.is_some()) {
        match problem {
            None => return Ok(format!("{} already installed", d.name)),
            Some(CM_PROB_DISABLED) => {
                enable(d.hardware_id).map_err(|e| format!("cannot enable the device: {e}"))?;
                return Ok(format!("{} enabled", d.name));
            }
            // Some other problem (a missing or broken driver): reinstall it below.
            Some(_) => {}
        }
    } else {
        create_device(d, &inf).map_err(|e| format!("cannot create the device: {e}"))?;
    }
    let mut reboot = windows::core::BOOL(0);
    // SAFETY: valid strings; the out parameter is a local.
    unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            &HSTRING::from(d.hardware_id),
            &HSTRING::from(inf.as_os_str()),
            INSTALLFLAG_FORCE,
            Some(&mut reboot),
        )
    }
    .map_err(|e| format!("cannot install the driver from {}: {e}", inf.display()))?;
    Ok(format!("{} installed{}", d.name, if reboot.as_bool() { " (restart Windows to finish)" } else { "" }))
}

/// The driver package's INF: from the Windows driver store if it is there, or else from the Steam
/// service's folder. Only a PC that has used Remote Play (or otherwise installed the drivers) has
/// them in the store, and looking nowhere else made the installation fail on the others.
fn find_inf(d: &Driver) -> Result<PathBuf, String> {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let store = root.join(r"System32\DriverStore\FileRepository");
    let common = std::env::var_os("CommonProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| r"C:\Program Files (x86)\Common Files".into());
    let steam = common.join(r"Steam\drivers\Windows10\x64");
    find_inf_in(d, &store, &steam).ok_or_else(|| {
        format!(
            "Steam's driver is not on this PC (no {} in {} or {}). It comes with the Steam client: \
             start Steam once, or reinstall it if that does not help, and try again",
            d.inf,
            store.display(),
            steam.display()
        )
    })
}

fn find_inf_in(d: &Driver, store: &Path, steam: &Path) -> Option<PathBuf> {
    let inf_in = |dir: &Path| {
        let files = std::fs::read_dir(dir).ok()?;
        Some(files.flatten().find(|f| f.file_name().to_string_lossy().eq_ignore_ascii_case(d.inf))?.path())
    };
    // `FileRepository\steamstreamingspeakers.inf_amd64_<hash>\SteamStreamingSpeakers.inf`; the
    // newest when Steam updated it.
    let prefix = format!("{}_", d.inf);
    let stored = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().to_lowercase().starts_with(&prefix))
        .filter_map(|e| Some((e.metadata().and_then(|m| m.modified()).ok()?, inf_in(&e.path())?)))
        .max();
    stored.map(|(_, inf)| inf).or_else(|| inf_in(steam))
}

/// A device info set, destroyed on drop.
struct DevInfo(HDEVINFO);

impl Drop for DevInfo {
    fn drop(&mut self) {
        // SAFETY: a set we created.
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

/// The hardware IDs of a device (a REG_MULTI_SZ), lowercase.
fn hardware_ids(set: &DevInfo, info: &SP_DEVINFO_DATA) -> Vec<String> {
    let mut buf = vec![0u8; 1024];
    // SAFETY: the buffer's length is passed along with it.
    if unsafe { SetupDiGetDeviceRegistryPropertyW(set.0, info, SPDRP_HARDWAREID, None, Some(&mut buf), None) }.is_err() {
        return Vec::new();
    }
    let wide: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
    wide.split(|&c| c == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf16_lossy(s).to_lowercase()).collect()
}

/// Calls `f` on every present device with `hardware_id`.
fn for_each_device(
    hardware_id: &str,
    mut f: impl FnMut(&DevInfo, &SP_DEVINFO_DATA) -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    // SAFETY: enumeration over a set we own.
    unsafe {
        let set = DevInfo(SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES | DIGCF_PRESENT)?);
        let wanted = hardware_id.to_lowercase();
        for i in 0.. {
            let mut info = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInfo(set.0, i, &mut info).is_err() {
                break;
            }
            if hardware_ids(&set, &info).contains(&wanted) {
                f(&set, &info)?;
            }
        }
    }
    Ok(())
}

/// Present devices with `hardware_id`, with their problem code if they have one.
fn present_devices(hardware_id: &str) -> windows::core::Result<Vec<(u32, Option<CM_PROB>)>> {
    let mut out = Vec::new();
    for_each_device(hardware_id, |_, info| {
        let mut status = CM_DEVNODE_STATUS_FLAGS(0);
        let mut problem = CM_PROB(0);
        // SAFETY: out parameters are locals.
        let ok = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, info.DevInst, 0) } == CR_SUCCESS;
        out.push((info.DevInst, (ok && status.0 & DN_HAS_PROBLEM.0 != 0).then_some(problem)));
        Ok(())
    })?;
    Ok(out)
}

/// Enables every disabled device with `hardware_id`, as Device Manager's "Enable device" does.
fn enable(hardware_id: &str) -> windows::core::Result<()> {
    for_each_device(hardware_id, |set, info| {
        let params = SP_PROPCHANGE_PARAMS {
            ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                InstallFunction: DIF_PROPERTYCHANGE,
            },
            StateChange: DICS_ENABLE,
            Scope: DICS_FLAG_GLOBAL,
            HwProfile: 0,
        };
        // SAFETY: the parameters live across both calls.
        unsafe {
            SetupDiSetClassInstallParamsW(
                set.0,
                Some(info),
                Some(&params.ClassInstallHeader),
                size_of::<SP_PROPCHANGE_PARAMS>() as u32,
            )?;
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(info))
        }
    })
}

/// Creates a root-enumerated device with the driver's hardware ID (no driver yet).
fn create_device(d: &Driver, inf: &Path) -> windows::core::Result<()> {
    // SAFETY: SetupAPI calls on a set we own, with buffers whose lengths are passed along.
    unsafe {
        let mut class = GUID::zeroed();
        let mut class_name = [0u16; 64];
        SetupDiGetINFClassW(&HSTRING::from(inf.as_os_str()), &mut class, &mut class_name, None)?;
        let set = DevInfo(SetupDiCreateDeviceInfoList(Some(&class), None)?);
        let mut info = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        SetupDiCreateDeviceInfoW(
            set.0,
            PCWSTR(class_name.as_ptr()),
            &class,
            &HSTRING::from(d.name),
            None,
            DICD_GENERATE_ID,
            Some(&mut info),
        )?;
        // REG_MULTI_SZ: the ID, then an empty string.
        let ids: Vec<u8> = d.hardware_id.encode_utf16().chain([0, 0]).flat_map(u16::to_le_bytes).collect();
        SetupDiSetDeviceRegistryPropertyW(set.0, &mut info, SPDRP_HARDWAREID, Some(&ids))?;
        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, Some(&info))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_driver_in_the_store_or_in_steams_folder() {
        let dir = std::env::temp_dir().join(format!("openlink-find-inf-{}", std::process::id()));
        let (store, steam) = (dir.join("store"), dir.join("steam"));
        let find = |d: &Driver| find_inf_in(d, &store, &steam);
        assert_eq!(find(&SPEAKERS), None, "neither folder exists");

        std::fs::create_dir_all(&steam).unwrap();
        for f in ["SteamStreamingSpeakers.inf", "SteamStreamingMicrophone.inf", "steamxbox.inf"] {
            std::fs::write(steam.join(f), "").unwrap();
        }
        assert_eq!(find(&SPEAKERS), Some(steam.join("SteamStreamingSpeakers.inf")));

        // Another package in the store, and one without its INF, change nothing.
        std::fs::create_dir_all(store.join("steamstreamingmicrophone.inf_amd64_1")).unwrap();
        assert_eq!(find(&SPEAKERS), Some(steam.join("SteamStreamingSpeakers.inf")));
        assert_eq!(find(&MICROPHONE), Some(steam.join("SteamStreamingMicrophone.inf")));

        let package = store.join("steamstreamingspeakers.inf_amd64_2");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("SteamStreamingSpeakers.inf"), "").unwrap();
        assert_eq!(find(&SPEAKERS), Some(package.join("SteamStreamingSpeakers.inf")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
