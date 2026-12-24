//! What the headset app shows while no PC is streaming to it: a line of text on a panel that stays
//! in front of the user. The text and the panel's place are worked out here, where they can be
//! tested; the Quest app draws them (`openlink-quest/src/status.rs`).

use glam::{Quat, Vec3};
use std::time::Duration;

/// How long a PC that stopped answering is waited for, with its last picture still shown, before
/// the status screen comes back and the search starts over: a short drop should go unnoticed.
pub const GONE_AFTER: Duration = Duration::from_secs(15);
/// The text of a new connection stays at least this long, unless a picture comes first: finding
/// the PC and connecting to it takes only milliseconds, too short to read.
pub const CONNECTING_SHOWN: Duration = Duration::from_millis(1500);

/// The way to the PC that was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    UsbNetwork,
    UsbAdb,
    WiFi,
    Hotspot,
    /// An address given by hand (`debug.openlink.server`).
    Address,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Waiting,
    Connecting(Via),
}

impl Phase {
    /// The title and the line below it.
    pub fn text(self) -> [&'static str; 2] {
        let line = match self {
            Phase::Waiting => "Waiting for a connection",
            Phase::Connecting(Via::UsbNetwork) => "Connecting over USB network link",
            Phase::Connecting(Via::UsbAdb) => "Connecting over USB (ADB)",
            Phase::Connecting(Via::WiFi) => "Connecting over Wi-Fi",
            Phase::Connecting(Via::Hotspot) => "Connecting over the PC hotspot",
            Phase::Connecting(Via::Address) => "Connecting to the PC",
        };
        ["OpenLink is running", line]
    }
}

/// The panel's place: upright, facing where the user was when it was put there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Panel {
    pub position: Vec3,
    pub orientation: Quat,
}

impl Panel {
    /// Metres from the head, and below it.
    const DISTANCE: f32 = 2.0;
    const BELOW: f32 = 0.1;
    /// It is left alone, like a sign on a wall, until the user turns or walks this far away from it.
    const TURNED: f32 = 50.0 * std::f32::consts::PI / 180.0;
    const MOVED: f32 = 1.0;
    const ROSE: f32 = 0.4;

    /// Where the panel belongs for a head at `position` looking along `orientation`'s -Z.
    pub fn follow(current: Option<Panel>, position: Vec3, orientation: Quat) -> Panel {
        let look = orientation * Vec3::NEG_Z;
        let level = Vec3::new(look.x, 0.0, look.z);
        // Looking almost straight up or down says little about which way the user faces.
        let clear = level.length() > 0.3;
        let ahead = level.try_normalize().unwrap_or(Vec3::NEG_Z);
        let place = Panel {
            position: position + ahead * Self::DISTANCE - Vec3::Y * Self::BELOW,
            orientation: Quat::from_rotation_y((-ahead.x).atan2(-ahead.z)),
        };
        let Some(panel) = current else { return place };
        let to_panel = Vec3::new(panel.position.x - position.x, 0.0, panel.position.z - position.z);
        let turned = clear && to_panel.angle_between(ahead) > Self::TURNED;
        let moved = (to_panel.length() - Self::DISTANCE).abs() > Self::MOVED;
        let rose = (panel.position.y - place.position.y).abs() > Self::ROSE;
        if turned || moved || rose {
            place
        } else {
            panel
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: Vec3 = Vec3::new(0.5, 1.7, -0.2);

    #[test]
    fn the_panel_is_ahead_and_faces_the_user() {
        for degrees in [0.0f32, 40.0, 90.0, 180.0, -135.0] {
            // Looking down a little makes no difference to where it stands.
            let look = Quat::from_rotation_y(degrees.to_radians()) * Quat::from_rotation_x(-0.4);
            let p = Panel::follow(None, HEAD, look);
            let to_head = (Vec3::new(HEAD.x, p.position.y, HEAD.z) - p.position).normalize();
            assert!((p.orientation * Vec3::Z - to_head).length() < 1e-5, "{degrees}");
            assert!((p.orientation * Vec3::Y - Vec3::Y).length() < 1e-5);
            assert!((p.position.y - (HEAD.y - Panel::BELOW)).abs() < 1e-5);
            let ahead = Quat::from_rotation_y(degrees.to_radians()) * Vec3::NEG_Z;
            assert!((-to_head - ahead).length() < 1e-5);
        }
    }

    #[test]
    fn the_panel_stays_until_the_user_turns_or_walks_away() {
        let p = Panel::follow(None, HEAD, Quat::IDENTITY);
        let after = |position, orientation| Panel::follow(Some(p), position, orientation);
        assert_eq!(after(HEAD + Vec3::X * 0.3, Quat::from_rotation_y(0.6)), p);
        // Straight up at the sky, and down at the feet.
        assert_eq!(after(HEAD, Quat::from_rotation_x(1.5)), p);
        assert_eq!(after(HEAD, Quat::from_rotation_y(2.0) * Quat::from_rotation_x(-1.5)), p);
        assert_ne!(after(HEAD, Quat::from_rotation_y(1.2)), p);
        assert_ne!(after(HEAD + Vec3::Z * 1.5, Quat::IDENTITY), p);
        assert_ne!(after(HEAD - Vec3::Y * 0.6, Quat::IDENTITY), p, "sat down");
    }
}
