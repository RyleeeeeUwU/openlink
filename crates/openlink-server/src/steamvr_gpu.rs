//! Linux: notices when a SteamVR client renders on another GPU than SteamVR's compositor, which
//! makes the dashboard and SteamVR's overlays invisible, and says how to start Steam instead.
//!
//! The compositor renders on the GPU we stream from (the driver sets
//! `Prop_GraphicsAdapterLuid_Uint64`) and shares each overlay's sync semaphores from there as
//! opaque fds. The dashboard and SteamVR's overlays are web pages drawn with OpenGL by
//! `steamwebhelper` (Steam's dashboard panel) and `vrwebhelper` (SteamVR's own), and their OpenVR
//! client copies each picture into a Vulkan image of its own device before handing it over.
//! Left alone, OpenGL and Vulkan both end up on the GPU driving the desktop, which Mesa's
//! device-select layer (loaded by every Vulkan process) lists first: on a laptop the integrated
//! GPU, which cannot import another GPU's semaphores. Every `SetOverlayTexture` fails and the
//! dashboard stays transparent, while the controller's laser still hits it. Measured on a laptop
//! RTX 4060 with an Intel iGPU, in the clients' `vrclient_<process>.txt`:
//!
//! - nothing set: `vkImportSemaphoreFdKHR failed with error -13`;
//! - NVIDIA's PRIME offload variables (OpenGL on NVIDIA): the same;
//! - `MESA_VK_DEVICE_SELECT=10de:28a0!` alone (only Vulkan on NVIDIA):
//!   `CVRSharedGLTexture::Init - failed to create shared Vulkan image`, as OpenGL and Vulkan
//!   must share a GPU to share textures;
//! - both: the dashboard renders.
//!
//! The driver cannot fix this from inside vrserver: those clients are not its children.
//! `steamwebhelper` is Steam's, and `vrdashboard`, which starts the `vrwebhelper`s, comes from
//! the SteamVR launch, so both inherit Steam's environment when SteamVR is started from Steam.

use crate::session::Status;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// What a client's log says when its pictures cannot reach the compositor: it cannot import
/// the compositor's semaphores (Vulkan on another GPU), or cannot share an OpenGL texture with
/// its Vulkan device (OpenGL on another GPU than Vulkan).
const FAILURES: [&str; 2] = ["vkImportSemaphoreFdKHR failed", "failed to create shared Vulkan image"];
const STARTUP: &str = " startup with PID=";
const CHECK_EVERY: Duration = Duration::from_secs(5);

/// Starts the background check, which writes its finding to [`Status::steamvr_gpu`].
pub fn start(status: Arc<Mutex<Status>>) {
    let spawned = std::thread::Builder::new().name("steamvr-gpu".into()).spawn(move || {
        let Some(dir) = steam_log_dir() else {
            log::info!("Steam's log folder not found; not checking which GPU SteamVR's clients use");
            return;
        };
        let mut logs: HashMap<PathBuf, (SystemTime, Option<String>)> = HashMap::new();
        let mut shown: Option<String> = None;
        loop {
            let failing = failing_clients(&dir, &mut logs);
            let message = (!failing.is_empty()).then(|| advice(&failing));
            if message != shown {
                if let Some(m) = &message {
                    log::warn!("{m}");
                }
                status.lock().unwrap().steamvr_gpu = message.clone();
                shown = message;
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
    if let Err(e) = spawned {
        log::error!("cannot start the SteamVR GPU check: {e}");
    }
}

/// Steam's `logs` folder, where SteamVR's clients write `vrclient_<process>.txt`.
fn steam_log_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    [
        ".steam/root/logs",
        ".steam/steam/logs",
        ".local/share/Steam/logs",
        ".var/app/com.valvesoftware.Steam/.local/share/Steam/logs",
    ]
    .iter()
    .map(|p| home.join(p))
    .find(|p| p.is_dir())
}

/// The running SteamVR clients whose log shows one of the [`FAILURES`] since they started, sorted.
/// `logs` caches each file's verdict by modification time, so unchanged logs are not reread.
fn failing_clients(dir: &Path, logs: &mut HashMap<PathBuf, (SystemTime, Option<String>)>) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut failing = Vec::new();
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("vrclient_") || !name.ends_with(".txt") || name.contains(".previous.") {
            continue;
        }
        let Ok(modified) = e.metadata().and_then(|m| m.modified()) else { continue };
        let verdict = match logs.get(&path) {
            Some((m, v)) if *m == modified => v.clone(),
            _ => {
                let v = std::fs::read(&path).ok().and_then(|b| failing_client(&String::from_utf8_lossy(&b)));
                logs.insert(path, (modified, v.clone()));
                v
            }
        };
        // The process may have exited since (SteamVR closed): only report live ones.
        if let Some((process, pid)) = verdict.as_deref().and_then(|v| v.split_once(':')) {
            if std::fs::metadata(format!("/proc/{pid}")).is_ok() && !failing.iter().any(|p| p == process) {
                failing.push(process.to_string());
            }
        }
    }
    failing.sort();
    failing
}

/// `"process:pid"` if the latest run in this `vrclient_*.txt` shows one of the [`FAILURES`].
/// Its lines look like `<date> [Info] - vrwebhelper 2.19.7 startup with PID=75666, config=…`;
/// the date is in the user's locale, so only the text after it is read.
fn failing_client(log: &str) -> Option<String> {
    let start = log.rfind(STARTUP)?;
    let line_start = log[..start].rfind('\n').map_or(0, |i| i + 1);
    let process = log[line_start..start].rsplit(" - ").next()?.split_whitespace().next()?;
    let pid: String = log[start + STARTUP.len()..].chars().take_while(char::is_ascii_digit).collect();
    let failed = FAILURES.iter().any(|f| log[start..].contains(f));
    (!pid.is_empty() && failed).then(|| format!("{process}:{pid}"))
}

/// What to tell the user: the command that starts Steam with OpenGL and Vulkan on our GPU.
fn advice(failing: &[String]) -> String {
    let gpu = openlink_protocol::gpu::pick().ok();
    let id = gpu.as_ref().map_or("VENDOR:DEVICE".to_string(), |g| format!("{:04x}:{:04x}", g.vendor_id, g.device_id));
    let command = match &gpu {
        // What made the dashboard render on an RTX 4060 laptop (see the module docs).
        Some(g) if g.vendor_id == 0x10de => format!(
            "__NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia __VK_LAYER_NV_optimus=NVIDIA_only \
             MESA_VK_DEVICE_SELECT={id}! steam"
        ),
        // Mesa's OpenGL follows DRI_PRIME. Untested: no such laptop yet.
        _ => format!("DRI_PRIME={id} MESA_VK_DEVICE_SELECT={id}! steam"),
    };
    format!(
        "SteamVR's dashboard and overlays are invisible: {} render{} on a different GPU than SteamVR{}. \
         Quit Steam and start it with `{command}`, then start SteamVR from Steam.",
        failing.join(", "),
        if failing.len() == 1 { "s" } else { "" },
        gpu.map_or(String::new(), |g| format!(" ({})", g.name)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_latest_run_only() {
        let failed_before = "\
Sat Dec 12 2026 23:29:49.014745 [Info] - vrwebhelper 2.19.7 startup with PID=66307, config=/x
sab dic 12 2026 23:29:49.446238 [Info] - CSharedSemaphoreLinux::ImportVulkanSemaphore - vkImportSemaphoreFdKHR failed with error -13
Sat Dec 12 2026 23:41:31.581415 [Info] - vrwebhelper 2.19.7 startup with PID=71791, config=/x
";
        assert_eq!(failing_client(failed_before), None);
        let failed_now = format!(
            "{failed_before}sab dic 12 2026 23:41:32.1 [Info] - CSharedSemaphoreLinux::ImportVulkanSemaphore - vkImportSemaphoreFdKHR failed with error -13\n"
        );
        assert_eq!(failing_client(&failed_now).as_deref(), Some("vrwebhelper:71791"));
        let gl_elsewhere = "x [Info] - steamwebhelper 2.19.7 startup with PID=76341, config=/x\n\
            x [Info] - CVRSharedGLTexture::Init - failed to create shared Vulkan image.\n";
        assert_eq!(failing_client(gl_elsewhere).as_deref(), Some("steamwebhelper:76341"));
        assert_eq!(failing_client("no runs here"), None);
    }
}
