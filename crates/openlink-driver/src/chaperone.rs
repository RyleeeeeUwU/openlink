//! SteamVR's play area, taken from the headset's own boundary.
//!
//! The Quest already has a boundary (its guardian) and a floor, and the headset sends poses in a
//! space whose floor is that boundary's floor (see the Quest app's `play_space`). So SteamVR
//! needs no room setup of its own: the driver hands it the whole chaperone setup through
//! `Prop_DriverProvidedChaperoneJson_String`, in the format of SteamVR's own
//! `chaperone_info.vrchap`, with the standing zero pose at the tracking origin. Without it
//! SteamVR asked for its room setup (dragging a controller around the room) on every new
//! universe, and a floor set there could disagree with the Quest's.
//!
//! SteamVR's chaperone stays hidden (`Prop_DriverProvidedChaperoneVisibility_Bool`): the
//! Quest draws its own boundary, and two of them, one of them a frame behind, would only
//! disagree. Applications still get the play area's size and corners.

use crate::host::host;
use crate::ovr::prop;
use crate::state::shared;
use openlink_protocol::{self as proto, PlayArea};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

/// The universe the headset tracks in. Not the "OLNK" (`0x4F4C4E4B`) of earlier versions: a
/// room setup made for that one through SteamVR (from before the driver provided its own)
/// could carry a floor of its own, so this universe starts without any.
pub const UNIVERSE_ID: u64 = 0x4F4C_4E4B_0000_0002;

/// SteamVR's own default for the height of the chaperone's walls.
const WALL_HEIGHT_M: f32 = 2.43;

/// Used until the headset has said what its boundary is, and when it never does.
pub fn default_area() -> PlayArea {
    PlayArea::centered(2.0, 2.0)
}

/// `chaperone_info.vrchap` with one universe: standing and seated zero poses at the tracking
/// origin (so SteamVR's floor is the headset's), the play area's size, and its rectangle as the
/// collision bounds: one wall (four corners, bottom to top) per side.
pub fn json(universe: u64, area: &PlayArea) -> String {
    let v = |x: f32| if x.is_finite() { x } else { 0.0 };
    let walls: Vec<String> = (0..4)
        .map(|i| {
            let ([ax, az], [bx, bz]) = (area.corners[i], area.corners[(i + 1) % 4]);
            let (ax, az, bx, bz) = (v(ax), v(az), v(bx), v(bz));
            format!(
                "[[{ax},0,{az}],[{ax},{WALL_HEIGHT_M},{az}],[{bx},{WALL_HEIGHT_M},{bz}],[{bx},0,{bz}]]"
            )
        })
        .collect();
    let zero = r#"{"translation":[0,0,0],"yaw":0}"#;
    format!(
        concat!(
            r#"{{"jsonid":"chaperone_info","version":5,"universes":[{{"#,
            r#""universeID":"{universe}","play_area":[{w},{d}],"collision_bounds":[{walls}],"#,
            r#""standing":{zero},"seated":{zero}}}]}}"#
        ),
        universe = universe,
        w = v(area.size[0]),
        d = v(area.size[1]),
        walls = walls.join(","),
        zero = zero,
    )
}

/// Gives SteamVR the universe and its play area. Called on the HMD's activation (with the
/// cached boundary) and whenever the headset's boundary changes.
pub fn apply(hmd_id: u32, area: &PlayArea) {
    let h = host();
    let c = h.container(hmd_id);
    h.set_u64(c, prop::CurrentUniverseId_Uint64, UNIVERSE_ID);
    h.set_bool(c, prop::DriverProvidedChaperoneVisibility_Bool, false);
    h.set_string(c, prop::DriverProvidedChaperoneJson_String, &json(UNIVERSE_ID, area));
}

/// The headset reported its boundary.
pub fn update(area: PlayArea) {
    let s = shared();
    {
        let mut current = s.play_area.lock().unwrap();
        if close(&current, &area) {
            return;
        }
        *current = area;
    }
    log::info!(
        "play area {:.2} x {:.2} m, corners {:?}",
        area.size[0],
        area.size[1],
        area.corners
    );
    if let Err(e) = cache::save(&area) {
        log::warn!("cannot save the play area for the next SteamVR start: {e}");
    }
    let id = s.hmd_id.load(Ordering::Acquire);
    if id != crate::ovr::k_unTrackedDeviceIndexInvalid {
        apply(id, &area);
    }
}

/// Within a centimetre everywhere: the boundary is re-read every few seconds and need not be
/// rewritten for float noise.
fn close(a: &PlayArea, b: &PlayArea) -> bool {
    let near = |x: f32, y: f32| (x - y).abs() < 0.01;
    a.size.iter().zip(b.size).all(|(&x, y)| near(x, y))
        && a.corners.iter().flatten().zip(b.corners.iter().flatten()).all(|(&x, &y)| near(x, y))
}

/// The last boundary, so SteamVR gets the right play area as soon as the HMD activates, before
/// any headset connects.
pub mod cache {
    use super::*;

    fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("openlink").join("last-play-area.bin"))
    }

    /// `None` when there is no cache or it is from another protocol version.
    pub fn load() -> Option<PlayArea> {
        proto::decode(&std::fs::read(path()?).ok()?).ok()
    }

    pub fn save(area: &PlayArea) -> std::io::Result<()> {
        let path = path().ok_or_else(|| std::io::Error::other("no config directory"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, proto::encode(area))?;
        std::fs::rename(tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vrchap_json() {
        let j = json(7, &PlayArea::centered(3.0, 2.0));
        assert!(j.starts_with(r#"{"jsonid":"chaperone_info","version":5,"universes":[{"universeID":"7","#), "{j}");
        assert!(j.contains(r#""play_area":[3,2]"#), "{j}");
        assert!(j.contains(r#"[[-1.5,0,-1],[-1.5,2.43,-1],[1.5,2.43,-1],[1.5,0,-1]]"#), "{j}");
        assert!(j.contains(r#""standing":{"translation":[0,0,0],"yaw":0}"#), "{j}");
        // Balanced, so SteamVR's parser gets one object.
        let depth = j.chars().fold(0i32, |d, c| d + matches!(c, '{' | '[') as i32 - matches!(c, '}' | ']') as i32);
        assert_eq!(depth, 0);
        assert!(!json(1, &PlayArea { size: [f32::NAN, 1.0], corners: [[0.0; 2]; 4] }).contains("NaN"));
    }

    #[test]
    fn small_changes_are_ignored() {
        let a = PlayArea::centered(3.0, 2.0);
        assert!(close(&a, &PlayArea::centered(3.004, 2.0)));
        assert!(!close(&a, &PlayArea::centered(3.1, 2.0)));
    }
}
