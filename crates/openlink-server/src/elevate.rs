//! Windows: the few things that need administrator rights.
//!
//! OpenLink itself runs without them (SteamVR's processes would not talk to an elevated one). What
//! does need them runs in a second, short-lived copy of this executable, which Windows asks the user
//! to allow. It has no window and its log is not ours, so it reports through a file.

use std::path::Path;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};

/// Runs `openlink <flag> <report file>` elevated, which must end up in [`helper_main`], and waits
/// for it: for as long as the consent dialog is open and the work takes.
pub fn run(flag: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find openlink.exe: {e}"))?;
    let report = std::env::temp_dir().join(format!("openlink{flag}-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&report);
    let params = HSTRING::from(format!("{flag} \"{}\"", report.display()));
    let file = HSTRING::from(exe.as_os_str());
    let verb = HSTRING::from("runas");
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: 0, // SW_HIDE
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call; the process handle it
    // returns is waited on and closed here.
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                "Cancelled: this needs your consent in the Windows administrator prompt.".into()
            } else {
                format!("cannot start the helper: {e}")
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
            (_, "") => Err(format!("the helper failed (exit code {code})")),
            (_, t) => Err(t.to_string()),
        }
    }
}

/// The elevated helper: does `work` and writes the outcome to `report` for [`run`]. Returns the
/// process's exit code.
pub fn helper_main(report: Option<&Path>, work: impl FnOnce() -> Result<String, String>) -> i32 {
    let (code, text) = match work() {
        Ok(t) => {
            log::info!("{t}");
            (0, t)
        }
        Err(e) => {
            log::error!("{e}");
            (1, e)
        }
    };
    if let Some(p) = report {
        let _ = std::fs::write(p, text);
    }
    code
}
