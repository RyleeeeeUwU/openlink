//! Windows: changing an audio device's format, as the Advanced tab of its properties does.
//!
//! Windows has no documented way to do that. The Sound settings use a COM interface, IPolicyConfig,
//! that has kept its shape since Windows 7 and that other programs rely on, too: Sunshine sets the
//! format of Steam's virtual speakers with it. It is declared here by hand and used for this one
//! call; where it fails, the window tells the user how to do it.

use std::ffi::c_void;
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, Result, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

const POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_POLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

/// The interface's methods up to the one we call.
#[repr(C)]
struct PolicyConfigVtbl {
    base: IUnknown_Vtbl,
    get_mix_format: *const c_void,
    get_device_format: *const c_void,
    reset_device_format: *const c_void,
    /// The endpoint's ID, its format, and the format Windows is to mix in (zeroed: its own choice).
    set_device_format:
        unsafe extern "system" fn(*mut c_void, PCWSTR, *mut WAVEFORMATEX, *mut WAVEFORMATEX) -> HRESULT,
}

/// `SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT` (ksmedia.h).
const STEREO: u32 = 0x3;

/// Sets the format of the endpoint with this ID to stereo PCM. COM must be initialized on this thread.
pub fn set_stereo_format(id: &str, rate: u32, bits: u16) -> Result<()> {
    let block = 2 * bits / 8;
    let mut format = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: 2,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: bits,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: bits },
        dwChannelMask: STEREO,
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    };
    let mut mix = WAVEFORMATEXTENSIBLE::default();
    let id = HSTRING::from(id);
    // SAFETY: the pointer comes from asking the object for exactly this interface, whose first
    // methods `PolicyConfigVtbl` lists in order; it is released once. The formats and the ID are
    // ours and outlive the call.
    unsafe {
        let client: IUnknown = CoCreateInstance(&POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
        let mut raw = std::ptr::null_mut();
        client.query(&IID_POLICY_CONFIG, &mut raw).ok()?;
        // Owns the reference; every interface starts with IUnknown's methods.
        let policy = IUnknown::from_raw(raw);
        let vtbl = &**policy.as_raw().cast::<*const PolicyConfigVtbl>();
        let format = (&raw mut format).cast::<WAVEFORMATEX>();
        (vtbl.set_device_format)(policy.as_raw(), PCWSTR(id.as_ptr()), format, (&raw mut mix).cast()).ok()
    }
}
