//! The space the headset tracks and renders in, which SteamVR's driver space mirrors: the
//! boundary's floor (OpenXR's STAGE), at the position and heading of the user's last recentre
//! (LOCAL), as a standalone app on the Quest sees the world.
//!
//! STAGE alone puts the floor where the Quest's guardian has it, but its origin and forward are
//! the boundary's: holding the Meta button to recentre changed nothing in SteamVR. LOCAL follows
//! the recentre but sits at eye height. So the origin is LOCAL's, dropped to STAGE's floor and
//! levelled to a heading: a recentre turns and moves SteamVR's world with the Quest's, and the
//! floor never moves. (This is OpenXR 1.1's LOCAL_FLOOR, built from spaces every Quest runtime
//! has.)
//!
//! The render loop owns the origin: it re-reads where LOCAL is in STAGE a few times a second
//! (a recentre or a newly drawn boundary moves it; the runtime's `ReferenceSpaceChangePending`
//! only says one is coming) and publishes it with a generation number. The tracking thread
//! rebuilds its own space from it when the generation changes, so both threads always agree on
//! the space the poses and the pictures' render poses are in.

use glam::{Quat, Vec3};
use openlink_protocol::PlayArea;
use openxr as xr;
use std::sync::Mutex;

/// The play space's origin as a pose in STAGE, with a generation number that changes with it.
#[derive(Default)]
pub struct PlayOrigin(Mutex<(u64, Option<xr::Posef>)>);

impl PlayOrigin {
    pub fn get(&self) -> (u64, xr::Posef) {
        let (generation, pose) = *self.0.lock().unwrap();
        (generation, pose.unwrap_or(xr::Posef::IDENTITY))
    }

    /// Sets the origin from where LOCAL is in STAGE; true when it moved (by more than 1 cm or
    /// half a degree, so tracking noise does not rebuild the spaces).
    pub fn update(&self, local_in_stage: xr::Posef) -> bool {
        let origin = floor_origin(local_in_stage);
        let mut current = self.0.lock().unwrap();
        if current.1.is_some_and(|c| same(&c, &origin)) {
            return false;
        }
        *current = (current.0 + 1, Some(origin));
        true
    }

    /// Whether an origin was ever read; until then the play space is STAGE as it is.
    pub fn known(&self) -> bool {
        self.0.lock().unwrap().1.is_some()
    }
}

/// The play space: STAGE offset to `origin`.
pub fn create<G>(session: &xr::Session<G>, origin: xr::Posef) -> xr::Result<xr::Space> {
    session.create_reference_space(xr::ReferenceSpaceType::STAGE, origin)
}

/// `local` dropped to the floor (y = 0 in STAGE) and turned to its heading alone.
pub fn floor_origin(local: xr::Posef) -> xr::Posef {
    let yaw = yaw_of(quat(local.orientation));
    let q = Quat::from_rotation_y(yaw);
    xr::Posef {
        orientation: xr::Quaternionf { x: q.x, y: q.y, z: q.z, w: q.w },
        position: xr::Vector3f { x: local.position.x, y: 0.0, z: local.position.z },
    }
}

/// The boundary's rectangle (`width` x `depth` around STAGE's origin, along its axes) in the
/// play space whose origin is `origin`.
pub fn play_area(bounds: xr::Extent2Df, origin: xr::Posef) -> PlayArea {
    let stage = PlayArea::centered(bounds.width, bounds.height);
    let inverse = quat(origin.orientation).inverse();
    let o = Vec3::new(origin.position.x, 0.0, origin.position.z);
    let corners = stage.corners.map(|[x, z]| {
        let p = inverse * (Vec3::new(x, 0.0, z) - o);
        [p.x, p.z]
    });
    PlayArea { size: stage.size, corners }
}

fn quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w).normalize()
}

/// Rotation about +Y that turns -Z (forward) to where `q` faces, ignoring pitch and roll.
fn yaw_of(q: Quat) -> f32 {
    let f = q * Vec3::NEG_Z;
    if f.x.abs() + f.z.abs() < 1e-4 {
        // Facing straight up or down: forward has no heading, the up vector's does.
        let u = q * Vec3::Y;
        return (u.x).atan2(u.z);
    }
    (-f.x).atan2(-f.z)
}

fn same(a: &xr::Posef, b: &xr::Posef) -> bool {
    let (pa, pb) = (a.position, b.position);
    let moved = Vec3::new(pa.x - pb.x, pa.y - pb.y, pa.z - pb.z).length();
    let turned = quat(a.orientation).angle_between(quat(b.orientation));
    moved < 0.01 && turned < 0.5f32.to_radians()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(p: [f32; 3], q: Quat) -> xr::Posef {
        xr::Posef {
            orientation: xr::Quaternionf { x: q.x, y: q.y, z: q.z, w: q.w },
            position: xr::Vector3f { x: p[0], y: p[1], z: p[2] },
        }
    }

    #[test]
    fn origin_is_on_the_floor_and_level() {
        let tilted = Quat::from_rotation_y(0.7) * Quat::from_rotation_x(0.2);
        let o = floor_origin(pose([1.0, 1.6, -2.0], tilted));
        assert_eq!((o.position.x, o.position.y, o.position.z), (1.0, 0.0, -2.0));
        assert!(quat(o.orientation).angle_between(Quat::from_rotation_y(0.7)) < 1e-4);
    }

    #[test]
    fn boundary_follows_the_recentre() {
        // Recentred 1 m to the right of the boundary's centre, facing left (-X in STAGE).
        let origin = floor_origin(pose([1.0, 1.7, 0.0], Quat::from_rotation_y(std::f32::consts::FRAC_PI_2)));
        let a = play_area(xr::Extent2Df { width: 4.0, height: 2.0 }, origin);
        assert_eq!(a.size, [4.0, 2.0]);
        // STAGE's corner (2, -1) is 1 m further along +X (behind the user now) and 1 m along
        // -Z (to their right): x = 1 (right), z = 1 (behind).
        let [x, z] = a.corners[1];
        assert!((x - 1.0).abs() < 1e-5 && (z - 1.0).abs() < 1e-5, "{:?}", a.corners);
    }

    #[test]
    fn generation_changes_only_on_real_moves() {
        let o = PlayOrigin::default();
        assert!(!o.known());
        assert!(o.update(pose([0.0, 1.6, 0.0], Quat::IDENTITY)));
        assert!(!o.update(pose([0.002, 1.5, 0.0], Quat::from_rotation_y(0.001))));
        assert_eq!(o.get().0, 1);
        assert!(o.update(pose([0.0, 1.6, 0.0], Quat::from_rotation_y(0.5))));
        assert_eq!(o.get().0, 2);
    }
}
