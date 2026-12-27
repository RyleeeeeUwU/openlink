//! Windows: running a part of this app with administrator rights.
//!
//! The app itself runs as the user. What needs more (installing audio devices, a firewall rule) is
//! done by a second `openlink.exe` that Windows starts elevated after asking for consent, with a
//! flag saying what to do and the name of a file to report the outcome in: an elevated process
//! cannot share its output with the one that asked for it.

use std::path::Path;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};

/// Runs this executable elevated with `flag` and waits for what it reports ([`report`]). `purpose`
/// completes "Windows asks for administrator consent to …". Blocks for as long as the consent
/// dialog and the work take.
pub fn run(flag: &str, purpose: &str) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find openlink.exe: {e}"))?;
    let name = format!("openlink{flag}-{}.txt", std::process::id());
    let report = std::env::temp_dir().join(name);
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
        // openlink.exe is a console program: no window for the helper.
        nShow: 0, // SW_HIDE
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call; the process handle it
    // returns is waited on and closed here.
    unsafe {
        if let Err(e) = ShellExecuteExW(&mut info) {
            return Err(if e.code() == ERROR_CANCELLED.to_hresult() {
                format!("cancelled: Windows asks for administrator consent to {purpose}")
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

/// The elevated helper's end: writes the outcome to the file [`run`] named. Returns the process's
/// exit code.
pub fn report(what: &str, result: Result<String, String>, file: Option<&Path>) -> i32 {
    let (code, text) = match result {
        Ok(t) => {
            log::info!("{what}: {t}");
            (0, t)
        }
        Err(e) => {
            log::error!("{what}: {e}");
            (1, e)
        }
    };
    if let Some(p) = file {
        let _ = std::fs::write(p, text);
    }
    code
}
