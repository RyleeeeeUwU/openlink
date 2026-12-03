//! Windows: the headset's audio devices, as SteamVR should know them.
//!
//! The OpenLink server streams whatever plays on the default output device to the headset and
//! plays the headset's microphone into Steam's virtual "Steam Streaming Microphone" (see the
//! server's `audio::install`). Naming Steam's virtual devices as the HMD's own
//! (`Prop_Audio_DefaultPlaybackDeviceId_String` and `…RecordingDeviceId_String`) makes SteamVR
//! switch Windows to them while it runs and back afterwards, exactly as with a native headset,
//! and its "Audio" settings can override that. Without the devices nothing is set and Windows'
//! own defaults stay.

use windows::core::PWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eRender, EDataFlow, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};

/// Steam's virtual output: silent locally, captured by the server in loopback.
const PLAYBACK: &str = "steam streaming speakers";
/// Steam's virtual microphone, whose input side carries the headset's microphone.
const RECORDING: &str = "steam streaming microphone";

/// Endpoint IDs (as `IMMDevice::GetId` gives them) for the headset's playback and recording
/// devices, where they exist.
pub fn headset_endpoints() -> (Option<String>, Option<String>) {
    // vrserver's threads have their own COM apartments; enumerate on a thread of our own.
    std::thread::spawn(|| {
        // SAFETY: COM for this short-lived thread; every object stays on it.
        let Ok(enumerator) = (unsafe {
            if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                return (None, None);
            }
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            return (None, None);
        };
        (find(&enumerator, eRender, PLAYBACK), find(&enumerator, eCapture, RECORDING))
    })
    .join()
    .unwrap_or((None, None))
}

/// The ID of the active endpoint of `flow` whose name contains `name` (lowercase).
fn find(enumerator: &IMMDeviceEnumerator, flow: EDataFlow, name: &str) -> Option<String> {
    // SAFETY: enumeration and property reads on live interfaces; GetId returns a CoTaskMem
    // string we free.
    unsafe {
        let all = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE).ok()?;
        for i in 0..all.GetCount().ok()? {
            let Ok(device) = all.Item(i) else { continue };
            let friendly = device
                .OpenPropertyStore(STGM_READ)
                .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_default();
            if friendly.to_lowercase().contains(name) {
                let id: PWSTR = device.GetId().ok()?;
                let s = id.to_string().ok();
                CoTaskMemFree(Some(id.0 as *const _));
                return s;
            }
        }
        None
    }
}
