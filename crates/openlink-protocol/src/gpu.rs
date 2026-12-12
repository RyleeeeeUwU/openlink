//! Linux: which GPU streams. The driver allocates the compositor's textures on it, tells SteamVR
//! to render there, and the server encodes on it, so all three must agree. On a laptop with an
//! integrated GPU and a discrete NVIDIA one, `/dev/dri/renderD128` (what the driver used to
//! assume) is the integrated GPU, which cannot encode H.265 at all without a debug flag, and
//! SteamVR's compositor picked either GPU on its own: on the NVIDIA one it imported the
//! integrated GPU's linear dmabufs and hung in its first frames.
//!
//! The choice is the GPU that can encode H.265 with Vulkan Video, a discrete one before an
//! integrated one, then the one with the most device-local memory. `OPENLINK_RENDER_NODE`
//! (a path such as `/dev/dri/renderD129`) overrides it.

use ash::vk;
use std::ffi::CStr;

/// One Vulkan device with a DRM render node.
#[derive(Debug, Clone)]
pub struct Gpu {
    pub name: String,
    /// PCI vendor ID.
    pub vendor_id: u32,
    /// PCI device ID.
    pub device_id: u32,
    /// `st_rdev` of the render node.
    pub render_node: u64,
    /// The render node's path, e.g. `/dev/dri/renderD129`.
    pub path: String,
    /// The first 8 bytes of the device's Vulkan `deviceUUID`, little-endian: what SteamVR's
    /// Linux compositor matches `Prop_GraphicsAdapterLuid_Uint64` against (its log prints it as
    /// "HMD deviceUUID is ...").
    pub steamvr_id: u64,
    pub discrete: bool,
    /// Has `VK_KHR_video_encode_h265`.
    pub encodes_h265: bool,
    /// Largest device-local heap, bytes.
    pub vram: u64,
}

/// Every Vulkan device that has a DRM render node, in the loader's order.
pub fn list() -> Result<Vec<Gpu>, String> {
    // SAFETY: loading the system Vulkan loader; nothing else uses this entry.
    let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("cannot load Vulkan: {e}"))?;
    let app = vk::ApplicationInfo::default().application_name(c"openlink-gpu").api_version(vk::API_VERSION_1_1);
    // SAFETY: valid create info.
    let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .map_err(|e| format!("vkCreateInstance: {e:?}"))?;
    // SAFETY: valid instance; destroyed below whatever happens.
    let gpus = unsafe { devices(&instance) };
    // SAFETY: nothing created from the instance is still alive.
    unsafe { instance.destroy_instance(None) };
    gpus
}

/// # Safety
/// `instance` is a valid Vulkan 1.1 instance.
unsafe fn devices(instance: &ash::Instance) -> Result<Vec<Gpu>, String> {
    let pdevs = instance.enumerate_physical_devices().map_err(|e| format!("vkEnumeratePhysicalDevices: {e:?}"))?;
    let mut out = Vec::new();
    for pdev in pdevs {
        let props = instance.get_physical_device_properties(pdev);
        let exts = instance.enumerate_device_extension_properties(pdev).unwrap_or_default();
        let has = |n: &CStr| exts.iter().any(|e| e.extension_name_as_c_str() == Ok(n));
        if props.api_version < vk::API_VERSION_1_1 || !has(ash::ext::physical_device_drm::NAME) {
            continue;
        }
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut id = vk::PhysicalDeviceIDProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm).push_next(&mut id);
        instance.get_physical_device_properties2(pdev, &mut props2);
        if drm.has_render == 0 {
            continue;
        }
        let render_node = libc::makedev(drm.render_major as u32, drm.render_minor as u32);
        let mem = instance.get_physical_device_memory_properties(pdev);
        let vram = mem.memory_heaps[..mem.memory_heap_count as usize]
            .iter()
            .filter(|h| h.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL))
            .map(|h| h.size)
            .max()
            .unwrap_or(0);
        let mut uuid = [0u8; 8];
        uuid.copy_from_slice(&id.device_uuid[..8]);
        out.push(Gpu {
            name: props.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            vendor_id: props.vendor_id,
            device_id: props.device_id,
            render_node,
            path: render_node_path(render_node).unwrap_or_else(|| format!("/dev/dri/renderD{}", drm.render_minor)),
            steamvr_id: u64::from_le_bytes(uuid),
            discrete: props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU,
            encodes_h265: has(ash::khr::video_encode_h265::NAME),
            vram,
        });
    }
    Ok(out)
}

/// The path of the render node with `st_rdev` `rdev`, from `/dev/dri`.
fn render_node_path(rdev: u64) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    std::fs::read_dir("/dev/dri").ok()?.flatten().find_map(|e| {
        let path = e.path();
        let name = path.file_name()?.to_str()?;
        (name.starts_with("renderD") && std::fs::metadata(&path).ok()?.rdev() == rdev)
            .then(|| path.to_string_lossy().into_owned())
    })
}

/// The best of `gpus` to stream from: one that can encode H.265, discrete before integrated,
/// then the most video memory. An earlier entry wins a tie (the loader's order).
pub fn best(gpus: &[Gpu]) -> Option<&Gpu> {
    gpus.iter().rev().max_by_key(|g| (g.encodes_h265, g.discrete, g.vram))
}

/// The GPU to stream from: `OPENLINK_RENDER_NODE`'s if set, otherwise [`best`]. Logs every
/// GPU considered.
pub fn pick() -> Result<Gpu, String> {
    let gpus = list()?;
    for g in &gpus {
        log::info!(
            "GPU {} ({}, vendor {:#06x}, {}, {} MiB, H.265 encode: {})",
            g.name,
            g.path,
            g.vendor_id,
            if g.discrete { "discrete" } else { "not discrete" },
            g.vram >> 20,
            if g.encodes_h265 { "yes" } else { "no" }
        );
    }
    if let Ok(path) = std::env::var("OPENLINK_RENDER_NODE") {
        use std::os::unix::fs::MetadataExt;
        let rdev = std::fs::metadata(&path).map_err(|e| format!("OPENLINK_RENDER_NODE {path}: {e}"))?.rdev();
        return gpus
            .into_iter()
            .find(|g| g.render_node == rdev)
            .ok_or_else(|| format!("OPENLINK_RENDER_NODE {path} is not a Vulkan device's render node"));
    }
    best(&gpus).cloned().ok_or_else(|| "no Vulkan device has a DRM render node".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, encodes_h265: bool, discrete: bool, vram_gib: u64) -> Gpu {
        Gpu {
            name: name.into(),
            vendor_id: 0,
            device_id: 0,
            render_node: 0,
            path: String::new(),
            steamvr_id: 0,
            discrete,
            encodes_h265,
            vram: vram_gib << 30,
        }
    }

    #[test]
    fn prefers_a_discrete_encoder() {
        // A laptop: the integrated GPU is listed first and cannot encode.
        let laptop = [gpu("intel", false, false, 16), gpu("nvidia", true, true, 8)];
        assert_eq!(best(&laptop).unwrap().name, "nvidia");
        // An integrated GPU that encodes still loses to a discrete one.
        let both = [gpu("amd igpu", true, false, 16), gpu("amd", true, true, 16)];
        assert_eq!(best(&both).unwrap().name, "amd");
        // Without an encoder anywhere, still a discrete GPU, so SteamVR at least runs well.
        let none = [gpu("a", false, false, 4), gpu("b", false, true, 4)];
        assert_eq!(best(&none).unwrap().name, "b");
        // Equal GPUs: the loader's first.
        let twins = [gpu("first", true, true, 8), gpu("second", true, true, 8)];
        assert_eq!(best(&twins).unwrap().name, "first");
        assert!(best(&[]).is_none());
    }
}
