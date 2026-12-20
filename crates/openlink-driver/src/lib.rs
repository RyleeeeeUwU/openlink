//! OpenLink SteamVR driver.
//!
//! Loaded by `vrserver` through [`HmdDriverFactory`]. It registers one HMD and two Touch
//! controllers, receives already-clock-corrected tracking from the OpenLink server over
//! loopback, and hands it to SteamVR the moment it arrives. It deliberately has no networking
//! to the headset, no encoder and no UI: all of that lives in the server process so a crash or
//! restart there never takes SteamVR down.

#[cfg(windows)]
mod audio;
pub mod chaperone;
pub mod devices;
#[cfg(any(target_os = "linux", windows))]
pub mod direct_mode;
#[cfg(target_os = "linux")]
mod gbm;
pub mod host;
pub mod link;
pub mod ovr;
pub mod presence;
#[cfg(any(target_os = "linux", windows))]
mod smoothing;
pub mod state;
#[cfg(any(target_os = "linux", windows))]
mod stats;
#[cfg(any(target_os = "linux", windows))]
mod video;

/// What this library was built from (`build.rs`). The desktop app looks for it in the file
/// (`server/src/setup.rs`) to tell whether SteamVR has the driver that fits it.
#[used]
static BUILD_MARK: &str = concat!("openlink-driver-build:", env!("OPENLINK_DRIVER_BUILD"), ";");

use devices::{controller_serial, Controller, Hmd, HMD_SERIAL};
use host::{host, Host, VrLogger};
use openlink_protocol::{FromDriver, Hand, HapticPulse};
use ovr::*;
use state::shared;
use std::ffi::{c_char, c_void, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;

/// Run `f`, turning a panic into `fallback` so it never unwinds into vrserver.
pub(crate) fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(e) => {
            let msg = e
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| e.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".into());
            log::error!("panic in driver callback: {msg}");
            fallback
        }
    }
}

// ------------------------------------------------------------------------------------------------
// IServerTrackedDeviceProvider
// ------------------------------------------------------------------------------------------------

#[repr(C)]
struct Provider {
    vtable: &'static IServerTrackedDeviceProvider_Vtbl,
}

static PROVIDER_VTBL: IServerTrackedDeviceProvider_Vtbl = IServerTrackedDeviceProvider_Vtbl {
    Init: provider_init,
    Cleanup: provider_cleanup,
    GetInterfaceVersions: provider_interface_versions,
    RunFrame: provider_run_frame,
    ShouldBlockStandbyMode: provider_block_standby,
    EnterStandby: provider_noop,
    LeaveStandby: provider_noop,
};

struct SyncProvider(Provider);
// SAFETY: only contains a pointer to an immutable static vtable.
unsafe impl Sync for SyncProvider {}
static PROVIDER: SyncProvider = SyncProvider(Provider {
    vtable: &PROVIDER_VTBL,
});

static LINK: Mutex<Option<link::Link>> = Mutex::new(None);
#[cfg(any(target_os = "linux", windows))]
pub(crate) static VSYNC: Mutex<Option<direct_mode::VsyncThread>> = Mutex::new(None);
#[cfg(any(target_os = "linux", windows))]
static VIDEO: Mutex<Option<video::VideoLink>> = Mutex::new(None);

unsafe extern "C" fn provider_init(
    _this: *mut c_void,
    ctx: *mut Iface<IVRDriverContext_Vtbl>,
) -> EVRInitError {
    guard(VRInitError_Driver_Failed, || {
        let host = match Host::init(ctx) {
            Ok(h) => h,
            Err(e) => return e,
        };
        let _ = log::set_logger(&VrLogger).map(|()| log::set_max_level(log::LevelFilter::Info));
        log::info!("OpenLink driver {} initialising ({BUILD_MARK})", env!("CARGO_PKG_VERSION"));
        shared();

        // Device objects must outlive the driver; SteamVR keeps raw pointers to them.
        let hmd: &'static mut Hmd = Box::leak(Box::new(Hmd::default()));
        if !host.add_device(HMD_SERIAL, TrackedDeviceClass_HMD, (hmd as *mut Hmd).cast()) {
            log::error!("SteamVR refused the HMD");
            return VRInitError_Driver_Failed;
        }
        for hand in [Hand::Left, Hand::Right] {
            let c: &'static mut Controller = Box::leak(Box::new(Controller::new(hand)));
            if !host.add_device(
                controller_serial(hand),
                TrackedDeviceClass_Controller,
                (c as *mut Controller).cast(),
            ) {
                log::warn!("SteamVR refused the {hand:?} controller");
            }
        }

        match link::Link::start() {
            Ok(l) => *LINK.lock().unwrap() = Some(l),
            Err(e) => {
                log::error!(
                    "cannot bind loopback port {}: {e}",
                    openlink_protocol::DRIVER_PORT
                );
                return VRInitError_Driver_Failed;
            }
        }
        #[cfg(any(target_os = "linux", windows))]
        if devices::use_direct_mode() {
            match video::VideoLink::start() {
                Ok(v) => *VIDEO.lock().unwrap() = Some(v),
                Err(e) => log::error!("cannot start video link: {e}"),
            }
        }
        VRInitError_None
    })
}

unsafe extern "C" fn provider_cleanup(_this: *mut c_void) {
    guard((), || {
        log::info!("OpenLink driver shutting down");
        #[cfg(any(target_os = "linux", windows))]
        {
            VSYNC.lock().unwrap().take();
            VIDEO.lock().unwrap().take();
        }
        LINK.lock().unwrap().take();
    })
}

unsafe extern "C" fn provider_interface_versions(_this: *mut c_void) -> *const *const c_char {
    INTERFACE_VERSIONS.0.as_ptr()
}

unsafe extern "C" fn provider_run_frame(_this: *mut c_void) {
    guard((), || {
        while let Some(ev) = host().poll_event() {
            let kind = ev.event_type();
            if kind == VREvent_Input_HapticVibration {
                forward_haptic(&ev.haptic());
            } else if kind == VREvent_SteamVRSectionSettingChanged {
                preferred_refresh_rate_changed();
            }
        }
    })
}

/// While a headset streams tracking, SteamVR should not go to standby (it judges use by the
/// head's motion, which reaches it with scaled-down velocity; see `link`).
unsafe extern "C" fn provider_block_standby(_this: *mut c_void) -> bool {
    state::shared().tracking_active.load(std::sync::atomic::Ordering::Acquire)
}

unsafe extern "C" fn provider_noop(_this: *mut c_void) {}

/// SteamVR's video settings list the headset's rates (`DisplayAvailableFrameRates`); picking one
/// saves `steamvr/preferredRefreshRate` and sends `VREvent_SteamVRSectionSettingChanged`.
/// SteamVR cannot switch a streamed display itself (it answers its own change with
/// `VREvent_Compositor_DisplayModeNotSupported`), so the server is asked to stream at the new
/// rate. It saves it as its own setting, and the headset, the encoder and SteamVR's display
/// follow it like a rate picked in the desktop app. The same event comes for every other
/// `steamvr` setting, and for our own write of the rate (`link`): those leave the rate as it
/// is and are ignored.
fn preferred_refresh_rate_changed() {
    let Some(hz) = devices::preferred_refresh_rate() else { return };
    let current = state::shared().display.lock().unwrap().refresh_rate;
    if (hz - current).abs() < 0.5 {
        return;
    }
    log::info!("SteamVR's refresh rate set to {hz} Hz (streaming at {current} Hz); asking the server");
    if let Some(link) = LINK.lock().unwrap().as_ref() {
        link.send(&FromDriver::RefreshRate { hz });
    }
}

fn forward_haptic(v: &VREvent_HapticVibration_t) {
    let s = shared();
    let hand = [Hand::Left, Hand::Right].into_iter().find(|&hand| {
        s.controllers[hand as usize]
            .handles
            .lock()
            .unwrap()
            .is_some_and(|h| h.haptic == v.componentHandle)
    });
    let Some(hand) = hand else { return };
    if let Some(link) = LINK.lock().unwrap().as_ref() {
        link.send(&FromDriver::Haptics(HapticPulse {
            hand,
            duration_s: v.fDurationSeconds,
            frequency_hz: v.fFrequency,
            amplitude: v.fAmplitude,
        }));
    }
}

// ------------------------------------------------------------------------------------------------
// Entry point
// ------------------------------------------------------------------------------------------------

/// Called by vrserver once per interface it wants from the driver library.
///
/// # Safety
/// Called by SteamVR with a valid NUL-terminated interface name and a valid (or null) out
/// pointer.
#[no_mangle]
pub unsafe extern "C" fn HmdDriverFactory(
    interface_name: *const c_char,
    return_code: *mut i32,
) -> *mut c_void {
    let wanted = !interface_name.is_null()
        && CStr::from_ptr(interface_name).to_bytes_with_nul()
            == IServerTrackedDeviceProvider_Version;
    if wanted {
        return (&PROVIDER.0 as *const Provider).cast_mut().cast();
    }
    if !return_code.is_null() {
        *return_code = VRInitError_Init_InterfaceNotFound;
    }
    std::ptr::null_mut()
}
