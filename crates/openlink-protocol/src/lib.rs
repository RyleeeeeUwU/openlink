//! OpenLink wire protocol.
//!
//! Three links use these types:
//!
//! * **headset <-> server**: [`HeadsetMessage`] / [`ServerMessage`] over UDP (tracking, input,
//!   haptics, clock sync), and the [`video`] stream on the same socket.
//! * **server <-> SteamVR driver**: [`ToDriver`] / [`FromDriver`] over loopback UDP. The driver
//!   lives inside `vrserver` and never touches the network itself; it only receives tracking that
//!   the server has already converted into the PC clock domain.
//!
//! * **audio**, both ways on the headset socket: [`audio`] (game audio to the headset, its
//!   microphone back).
//! * **driver -> server video**: [`video_ipc`], the compositor's textures (dmabufs on Linux,
//!   D3D11 shared textures on Windows) and per-frame metadata.
//! * **USB cable**: the headset link's datagrams tunnelled over `adb reverse` TCP ([`usb`]).
//!
//! Every datagram is `[MAGIC: 4][PROTOCOL_VERSION: u16 LE][postcard payload]`.

pub mod audio;
pub mod clock;
pub mod fec;
pub mod foveation;
#[cfg(all(target_os = "linux", feature = "gpu"))]
pub mod gpu;
pub mod net;
pub mod time;
pub mod usb;
pub mod video;
pub mod video_ipc;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub const MAGIC: [u8; 4] = *b"OLNK";
/// Bumped on any incompatible change to a message below.
pub const PROTOCOL_VERSION: u16 = 23;

/// [`HeadsetInfo::high_refresh_rates`] by model name, for the headset to probe before it has a
/// `HeadsetInfo`.
pub fn high_refresh_rates(model: &str) -> &'static [f32] {
    let m: String = model.to_ascii_lowercase().split_whitespace().collect();
    if m.contains("quest3") && !m.contains("quest3s") {
        &[144.0, 165.0, 207.0, 240.0]
    } else {
        &[]
    }
}

/// UDP port the server listens on for headsets.
pub const SERVER_PORT: u16 = 9757;
/// Loopback UDP port the SteamVR driver listens on for the server.
pub const DRIVER_PORT: u16 = 9758;
/// Loopback UDP port the server listens on for the driver.
pub const SERVER_DRIVER_PORT: u16 = 9759;

/// Largest datagram we will ever produce for control/tracking traffic.
pub const MAX_DATAGRAM: usize = 1400;

// ------------------------------------------------------------------------------------------------
// Shared value types
// ------------------------------------------------------------------------------------------------

/// Position in metres, orientation as a unit quaternion `[x, y, z, w]`.
///
/// Coordinate system is the one shared by OpenXR's STAGE/LOCAL spaces and OpenVR's driver space:
/// +X right, +Y up, -Z forward.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pose {
    pub position: [f32; 3],
    pub orientation: [f32; 4],
}

impl Pose {
    pub const IDENTITY: Pose = Pose {
        position: [0.0; 3],
        orientation: [0.0, 0.0, 0.0, 1.0],
    };

    /// From a row-major 3x4 rigid transform (OpenVR's `HmdMatrix34_t`).
    pub fn from_matrix34(m: &[[f32; 4]; 3]) -> Pose {
        let (m00, m11, m22) = (m[0][0], m[1][1], m[2][2]);
        let trace = m00 + m11 + m22;
        let q = if trace > 0.0 {
            let s = (trace + 1.0).sqrt() * 2.0;
            [(m[2][1] - m[1][2]) / s, (m[0][2] - m[2][0]) / s, (m[1][0] - m[0][1]) / s, 0.25 * s]
        } else if m00 > m11 && m00 > m22 {
            let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
            [0.25 * s, (m[0][1] + m[1][0]) / s, (m[0][2] + m[2][0]) / s, (m[2][1] - m[1][2]) / s]
        } else if m11 > m22 {
            let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
            [(m[0][1] + m[1][0]) / s, 0.25 * s, (m[1][2] + m[2][1]) / s, (m[0][2] - m[2][0]) / s]
        } else {
            let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
            [(m[0][2] + m[2][0]) / s, (m[1][2] + m[2][1]) / s, 0.25 * s, (m[1][0] - m[0][1]) / s]
        };
        let n = q.iter().map(|v| v * v).sum::<f32>().sqrt();
        Pose { position: [m[0][3], m[1][3], m[2][3]], orientation: q.map(|v| v / n) }
    }
}

/// A pose plus its first derivatives, as reported by the headset runtime **at the sample time**.
///
/// Velocities are expressed in the same base space as the pose (world/stage space), which is what
/// `XrSpaceVelocity` returns.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Motion {
    pub pose: Pose,
    /// m/s, world space.
    pub linear_velocity: [f32; 3],
    /// rad/s, axis * angle, world space.
    pub angular_velocity: [f32; 3],
    pub flags: MotionFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MotionFlags(pub u8);

impl MotionFlags {
    pub const POSITION_VALID: u8 = 1 << 0;
    pub const ORIENTATION_VALID: u8 = 1 << 1;
    pub const POSITION_TRACKED: u8 = 1 << 2;
    pub const ORIENTATION_TRACKED: u8 = 1 << 3;
    pub const LINEAR_VELOCITY_VALID: u8 = 1 << 4;
    pub const ANGULAR_VELOCITY_VALID: u8 = 1 << 5;
    pub const ALL: MotionFlags = MotionFlags(0b11_1111);

    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
    pub fn is_tracked(self) -> bool {
        self.has(Self::POSITION_TRACKED) && self.has(Self::ORIENTATION_TRACKED)
    }
    pub fn is_valid(self) -> bool {
        self.has(Self::POSITION_VALID) && self.has(Self::ORIENTATION_VALID)
    }
}

/// Which Meta controllers a hand holds, and how SteamVR and games are told about them. The
/// names follow what Meta's own SteamVR driver (Link) reports, because games look for them to
/// pick controller models and bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControllerModel {
    /// Quest 2 Touch.
    Quest2,
    /// Quest 3 / 3S Touch Plus.
    QuestPlus,
    /// Touch Pro.
    QuestPro,
}

impl ControllerModel {
    /// The controllers a headset ships with, for when the headset cannot say which it has.
    pub fn from_headset_model(model: &str) -> Self {
        let m = model.to_ascii_lowercase();
        if m.contains("pro") {
            Self::QuestPro
        } else if m.contains("quest 3") || m.contains("quest3") {
            Self::QuestPlus
        } else {
            Self::Quest2
        }
    }

    /// From the OpenXR interaction profile the runtime bound the hand to.
    pub fn from_interaction_profile(profile: &str, headset_model: &str) -> Option<Self> {
        match profile {
            "/interaction_profiles/meta/touch_controller_plus" => Some(Self::QuestPlus),
            "/interaction_profiles/facebook/touch_controller_pro" => Some(Self::QuestPro),
            // Every Touch generation can bind to the plain profile; it only says "a Touch".
            "/interaction_profiles/oculus/touch_controller" => Some(Self::from_headset_model(headset_model)),
            _ => None,
        }
    }

    /// SteamVR's `RenderModelName`, shown in the SteamVR void and used by many games.
    pub fn render_model(self, hand: Hand) -> &'static str {
        match (self, hand) {
            (Self::Quest2, Hand::Left) => "oculus_quest2_controller_left",
            (Self::Quest2, Hand::Right) => "oculus_quest2_controller_right",
            (Self::QuestPlus, Hand::Left) => "oculus_quest_plus_controller_left",
            (Self::QuestPlus, Hand::Right) => "oculus_quest_plus_controller_right",
            (Self::QuestPro, Hand::Left) => "oculus_quest_pro_controller_left",
            (Self::QuestPro, Hand::Right) => "oculus_quest_pro_controller_right",
        }
    }

    /// SteamVR's `ModelNumber`. Link calls the Quest 2 by its code name, Miramar.
    pub fn model_number(self, hand: Hand) -> &'static str {
        match (self, hand) {
            (Self::Quest2, Hand::Left) => "Miramar (Left Controller)",
            (Self::Quest2, Hand::Right) => "Miramar (Right Controller)",
            (Self::QuestPlus, Hand::Left) => "Meta Quest 3 (Left Controller)",
            (Self::QuestPlus, Hand::Right) => "Meta Quest 3 (Right Controller)",
            (Self::QuestPro, Hand::Left) => "Meta Quest Pro (Left Controller)",
            (Self::QuestPro, Hand::Right) => "Meta Quest Pro (Right Controller)",
        }
    }

    pub fn manufacturer(self) -> &'static str {
        match self {
            Self::Quest2 => "Oculus",
            Self::QuestPlus | Self::QuestPro => "Meta",
        }
    }
}

/// SteamVR's `ModelNumber` for a headset, from its OpenXR system name ("Oculus Quest2",
/// "Meta Quest 3", ...), named as Link names it: the Quest 2 by its code name, the others as
/// the runtime does.
pub fn hmd_model_number(system_name: &str) -> &str {
    let m: String = system_name.to_ascii_lowercase().split_whitespace().collect();
    if m.contains("quest2") {
        "Miramar"
    } else {
        system_name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Hand {
    Left = 0,
    Right = 1,
}

/// Button bits for Touch / Touch Plus / Touch Pro controllers.
pub mod buttons {
    pub const A_X_CLICK: u32 = 1 << 0;
    pub const A_X_TOUCH: u32 = 1 << 1;
    pub const B_Y_CLICK: u32 = 1 << 2;
    pub const B_Y_TOUCH: u32 = 1 << 3;
    pub const MENU_CLICK: u32 = 1 << 4;
    pub const THUMBSTICK_CLICK: u32 = 1 << 5;
    pub const THUMBSTICK_TOUCH: u32 = 1 << 6;
    pub const THUMBREST_TOUCH: u32 = 1 << 7;
    pub const TRIGGER_TOUCH: u32 = 1 << 8;
    pub const GRIP_TOUCH: u32 = 1 << 9;
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ControllerInput {
    /// Bitset of [`buttons`] constants.
    pub buttons: u32,
    pub trigger: f32,
    pub grip: f32,
    pub thumbstick: [f32; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ControllerState {
    pub motion: Motion,
    pub input: ControllerInput,
}

/// One tracking snapshot. All motions were sampled at `sample_time_ns` (sender's clock).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TrackingSample {
    pub sample_time_ns: i64,
    pub hmd: Motion,
    pub controllers: [Option<ControllerState>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Fov {
    /// Radians; left and down are negative, as in `XrFovf`.
    pub angle_left: f32,
    pub angle_right: f32,
    pub angle_up: f32,
    pub angle_down: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadsetInfo {
    /// e.g. "Meta Quest 3".
    pub model: String,
    pub serial: String,
    /// Recommended per-eye render size reported by the headset runtime.
    pub eye_width: u32,
    pub eye_height: u32,
    pub refresh_rates: Vec<f32>,
    pub current_refresh_rate: f32,
    pub ipd_m: f32,
    pub fov: [Fov; 2],
    /// Codecs the headset decoder can handle.
    pub decoders: Vec<Codec>,
}

impl HeadsetInfo {
    /// Per-eye panel resolution.
    ///
    /// OpenXR only reports a *recommended* render size, which Quest runtimes set well below the
    /// panel (Quest 3: 1680x1760 for a 2064x2208 panel) to save GPU time in standalone apps.
    /// The panel size is not queryable, so it comes from the model name; an unknown headset
    /// falls back to its recommended size.
    pub fn panel_size(&self) -> (u32, u32) {
        let m: String = self.model.to_ascii_lowercase().split_whitespace().collect();
        if m.contains("quest3s") {
            (1832, 1920)
        } else if m.contains("quest3") {
            (2064, 2208)
        } else if m.contains("questpro") {
            (1800, 1920)
        } else if m.contains("quest2") {
            (1832, 1920)
        } else {
            (self.eye_width, self.eye_height)
        }
    }

    /// Refresh rates the model can run at beyond the common 72/80/90/120 Hz. Quest 3 on
    /// Horizon OS v2.7 and later: up to 207 Hz normally and 240 Hz in developer mode with display scaling on. Whether
    /// the headset really offers one right now is up to its runtime: the Quest app tries each
    /// and lists the ones accepted in [`refresh_rates`](Self::refresh_rates), and the stream
    /// uses the closest one listed.
    pub fn high_refresh_rates(&self) -> &'static [f32] {
        high_refresh_rates(&self.model)
    }

    /// Full-resolution per-eye size to encode at `percent` of [`render_size`](Self::render_size):
    /// at 100% the centre of view is encoded 1:1 with what SteamVR renders at its 100%, the
    /// density the lens resolves there. Foveation then squeezes the periphery (where the lens
    /// spreads the panel's pixels out) so the coded picture stays affordable. Even (video
    /// formats need that) and at least 2.
    ///
    /// Encoding at the panel's size instead (the old meaning of 100%) streamed the centre at
    /// 0.65x of what SteamVR rendered there, and the Quest compositor spread each streamed
    /// pixel over ~1.5 panel pixels: text came out soft however SteamVR supersampled, and no
    /// filter on either end (Lanczos-2 on the PC, Catmull-Rom on the Quest, sharpening) made a
    /// visible difference. The decoded stream itself was crisp.
    ///
    /// This is the size asked for; what is streamed is [`stream_size`](Self::stream_size),
    /// which keeps it within what can be decoded.
    pub fn encoded_size(&self, percent: u32) -> (u32, u32) {
        scale_size(self.render_size(), percent)
    }

    /// The picture to stream to this headset at these settings (see [`StreamSize::new`]).
    pub fn stream_size(&self, center_percent: u32, band_percent: u32) -> StreamSize {
        StreamSize::new(self.render_size(), &self.fov, center_percent, band_percent)
    }

    /// Pixels per degree at the center of the view, as Meta publishes them per model.
    ///
    /// The lens magnifies the middle of the panel less than its edges, so the panel's pixels
    /// are densest (per degree) at the center. A flat render target covering the same FOV has
    /// to be considerably larger than the panel to match that density; this is why other
    /// headsets' 100% in SteamVR is well above their panel size (Index: 1.4x). The lens profile
    /// is not queryable through OpenXR, so it comes from the model name like [`panel_size`].
    ///
    /// [`panel_size`]: Self::panel_size
    pub fn center_ppd(&self) -> Option<f32> {
        let m: String = self.model.to_ascii_lowercase().split_whitespace().collect();
        if m.contains("quest3s") {
            Some(20.0)
        } else if m.contains("quest3") {
            Some(25.0)
        } else if m.contains("questpro") {
            Some(22.0)
        } else if m.contains("quest2") {
            Some(20.0)
        } else {
            None
        }
    }

    /// How much larger than the panel a flat (rectilinear) render target must be, per axis, to
    /// match the panel's pixel density at the center of the view after lens distortion.
    ///
    /// A rectilinear image `w` pixels wide spanning tangents `[l, r]` has `w / (r - l)` pixels
    /// per radian at its center, so the matching width is the center density times the tangent
    /// span. Quest 3 (FOV 54/40/44/55 degrees, 25 PPD): 3174x3429 for a 2064x2208 panel, 1.54x
    /// on both axes. Never below 1, and 1 for a headset whose lens is unknown.
    pub fn lens_scale(&self) -> (f32, f32) {
        let Some(ppd) = self.center_ppd() else {
            return (1.0, 1.0);
        };
        let px_per_rad = ppd * 180.0 / std::f32::consts::PI;
        // Both eyes get one render size, so the wider span of the two decides.
        let span = |a: fn(&Fov) -> f32, b: fn(&Fov) -> f32| {
            self.fov.iter().map(|f| a(f).tan() - b(f).tan()).fold(0.0f32, f32::max)
        };
        let width = span(|f| f.angle_right, |f| f.angle_left);
        let height = span(|f| f.angle_up, |f| f.angle_down);
        let (pw, ph) = self.panel_size();
        let scale = |span: f32, panel: u32| {
            let s = px_per_rad * span / panel as f32;
            if s.is_finite() { s.clamp(1.0, 2.0) } else { 1.0 }
        };
        (scale(width, pw), scale(height, ph))
    }

    /// The per-eye render size SteamVR should recommend (its 100%): the panel enlarged by
    /// [`lens_scale`](Self::lens_scale), as a native headset's 100% is its panel size enlarged
    /// for its lens (Quest 3: 3172x3428). It does not depend on the encoded resolution, so
    /// changing that never restarts SteamVR. Even, so SteamVR's textures and a 100% stream
    /// have exactly the same size and the converter copies the centre 1:1.
    pub fn render_size(&self) -> (u32, u32) {
        let (pw, ph) = self.panel_size();
        let (sx, sy) = self.lens_scale();
        let scale = |v: u32, s: f32| (((v as f32 * s).round() as u32) & !1).max(2);
        (scale(pw, sx), scale(ph, sy))
    }
}

/// `percent` of a per-eye size, even and at least 2.
fn scale_size((w, h): (u32, u32), percent: u32) -> (u32, u32) {
    let scale = |v: u32| ((((v as u64 * percent as u64 + 50) / 100) as u32) & !1).max(2);
    (scale(w), scale(h))
}

/// Longest side of a coded picture (both eyes side by side) that can be streamed: what a Quest
/// 3's H.265 decoder takes, and NVIDIA's encoder.
pub const MAX_CODED_SIDE: u32 = 8192;
/// Most 16x16 blocks in a coded picture: the Quest 3 decoder's `block-count-range` (its
/// `media-codecs` dump), which is 8192x4320. Within 8192x8192 it is this limit that is met
/// first.
pub const MAX_CODED_BLOCKS: u32 = 138_240;
/// Encoders round the picture up to whole coding blocks or to their own granularity (NVIDIA:
/// 32x32), and it is the rounded picture the decoder has to take. 64 is H.265's largest block.
const CODED_ALIGN: u32 = 64;

/// Whether two eyes of this coded size, side by side, are a picture the headset can decode.
fn decodable((eye_width, eye_height): (u32, u32)) -> bool {
    let (w, h) = ((2 * eye_width).next_multiple_of(CODED_ALIGN), eye_height.next_multiple_of(CODED_ALIGN));
    w <= MAX_CODED_SIDE && h <= MAX_CODED_SIDE && (w / 16) * (h / 16) <= MAX_CODED_BLOCKS
}

/// The picture a pair of resolution settings gives, the one place that works it out: the
/// server's encoder, the headset's decoder and the settings page must all agree on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSize {
    /// The center resolution used: the setting, or less where that could not be decoded.
    pub center_percent: u32,
    /// Per-eye size the picture is shown at.
    pub eye: (u32, u32),
    pub foveation: Option<foveation::Foveation>,
}

impl StreamSize {
    /// `center_percent` of `render_size` ([`HeadsetInfo::render_size`]) with `band_percent` of
    /// each axis kept at full resolution (100: no foveation).
    ///
    /// The highest settings ask for more than a headset can decode (150% with an 85% band on a
    /// Quest 3: 8660x4678). Its decoder then refuses to start, and the picture is gone until
    /// the setting is lowered. So the center resolution is lowered, a percent at a time, to the
    /// first that can be decoded. It is the full-resolution size that shrinks, with the
    /// foveation worked out again for it, because shrinking the squeezed picture instead would
    /// take the band off whole pixels and blur it (see [`foveation`]).
    pub fn new(render_size: (u32, u32), fov: &[Fov; 2], center_percent: u32, band_percent: u32) -> Self {
        let fraction = band_percent.clamp(20, 100) as f32 / 100.0;
        let at = |center_percent: u32| {
            let eye = scale_size(render_size, center_percent);
            Self { center_percent, eye, foveation: foveation::Foveation::new(fraction, fov, eye) }
        };
        let mut size = at(center_percent.clamp(25, 200));
        while !decodable(size.coded_eye_size()) && size.center_percent > 1 {
            size = at(size.center_percent - 1);
        }
        size
    }

    /// Per-eye size of the encoded picture.
    pub fn coded_eye_size(&self) -> (u32, u32) {
        self.foveation.map_or(self.eye, |f| f.coded_eye_size())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Codec {
    H264,
    H265,
    Av1,
}

/// One device's battery.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BatteryState {
    /// Charge, 0.0 to 1.0.
    pub level: f32,
    pub charging: bool,
}

/// The headset's and controllers' batteries. `None` where the headset cannot tell: the
/// controllers' charge only reaches apps through an OpenXR extension not every runtime has,
/// and a controller that is off has no reading at all.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Batteries {
    pub hmd: Option<BatteryState>,
    /// Left, right.
    pub controllers: [Option<BatteryState>; 2],
}

/// The headset's boundary (the Quest's guardian), in the space tracking is sent in: its floor
/// is y = 0 and its origin is where the user last recentred (see the Quest app's `play_space`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlayArea {
    /// Width (along its own X) and depth (along its own Z) of the largest rectangle inside the
    /// boundary, metres: what OpenXR reports for the STAGE space and SteamVR calls the play area.
    pub size: [f32; 2],
    /// That rectangle's corners on the floor, `[x, z]` in tracking space, in order around it.
    /// They only line up with the axes until the user recentres facing another way.
    pub corners: [[f32; 2]; 4],
}

impl PlayArea {
    /// A `width` x `depth` rectangle centred on the origin and aligned with its axes.
    pub fn centered(width: f32, depth: f32) -> Self {
        let (x, z) = (width / 2.0, depth / 2.0);
        Self { size: [width, depth], corners: [[-x, -z], [x, -z], [x, z], [-x, z]] }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HapticPulse {
    pub hand: Hand,
    pub duration_s: f32,
    pub frequency_hz: f32,
    pub amplitude: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub codec: Codec,
    pub refresh_rate: f32,
    /// Encoded per-eye resolution before foveation: the size the headset displays at.
    pub eye_width: u32,
    pub eye_height: u32,
    /// Squeeze the edges of each eye before encoding (see [`foveation`]). Each frame carries the
    /// parameters it was encoded with; this is the current setting.
    pub foveation: Option<foveation::Foveation>,
    pub bitrate_bps: u64,
    /// The server streams game audio ([`audio::Stream::Speakers`]); the headset should play it.
    pub speakers: bool,
    /// The server wants the headset's microphone ([`audio::Stream::Microphone`]).
    pub microphone: bool,
    /// The headset is on the PC's own hotspot rather than a router's Wi-Fi, which it cannot
    /// tell by itself: for its status screen.
    pub hotspot: bool,
    /// How the headset's compositor sharpens the picture as it draws it onto the display.
    pub sharpening: Sharpening,
}

/// The sharpening of Horizon OS's own compositor (`XR_FB_composition_layer_settings`), which
/// has the same two kinds as Meta's Link. It costs the PC and the stream nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sharpening {
    Off,
    /// The cheap one.
    #[default]
    Normal,
    /// More of the headset's GPU, and stronger: it can draw halos around text.
    Quality,
}

impl StreamConfig {
    /// Per-eye size of the encoded picture: smaller than `eye_width` x `eye_height` when
    /// foveated.
    pub fn coded_eye_size(&self) -> (u32, u32) {
        let full = (self.eye_width, self.eye_height);
        self.foveation.map_or(full, |f| f.coded_eye_size())
    }
}

// ------------------------------------------------------------------------------------------------
// headset <-> server
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HeadsetMessage {
    Hello(HeadsetInfo),
    Tracking {
        seq: u32,
        sample: TrackingSample,
    },
    /// Reply to [`ServerMessage::ClockPing`]. `t1` = receive time, `t2` = send time, headset clock.
    ClockPong {
        t0: i64,
        t1: i64,
        t2: i64,
    },
    /// Sent every few seconds, so a lost datagram only delays the next reading.
    Battery(Batteries),
    /// The controllers actually in use (left, right), `None` while a hand has none. Sent every
    /// few seconds like [`HeadsetMessage::Battery`].
    Controllers([Option<ControllerModel>; 2]),
    /// Video frames were lost; the server should send an IDR. `frame` is the newest frame the
    /// headset has seen (lost, or dropped waiting for the IDR). Sent for every such frame: the
    /// server ignores those older than an IDR it has already sent or is about to send.
    VideoLoss {
        frame: u32,
    },
    /// A video frame reached the display for the first time. `present_ns` is echoed from
    /// [`video::FrameInfo`] (server clock); the rest are headset clock: frame complete off the
    /// network, handed to the decoder, decoded, photons. Together they give the true
    /// present-to-photon latency and where it goes.
    FrameDisplayed {
        present_ns: i64,
        received_ns: i64,
        queued_ns: i64,
        decoded_ns: i64,
        display_ns: i64,
    },
    /// The display's measured frame period (headset clock), more exact than its nominal rate.
    /// SteamVR is paced to it so frames are produced exactly as fast as they are shown.
    DisplayPeriod {
        period_ns: i64,
    },
    /// Shift SteamVR's vsync by this much (+ = later) so frames reach the display with a few
    /// milliseconds to spare: not so early that they wait a whole frame, not so late that
    /// jitter makes them miss it.
    VsyncShift {
        shift_ns: i64,
    },
    /// The headset's video counters since it connected, sent every second for the desktop
    /// app's statistics (the server works out rates from consecutive reports).
    VideoStats(HeadsetVideoStats),
    /// The boundary, sent every few seconds like [`HeadsetMessage::Battery`] and at once when it
    /// changes (a recentre moves it). Never sent by a headset without one.
    PlayArea(PlayArea),
    /// A piece of the headset's own log, sent while the desktop app gathers logs
    /// ([`ServerMessage::LogCapture`]). `seq` counts every piece of the capture, so the server
    /// can tell where lost datagrams left a gap; `text` is whole lines, at most
    /// [`MAX_LOG_TEXT`] bytes.
    Log {
        stream: LogStream,
        seq: u32,
        text: String,
    },
    Disconnect,
}

/// Which of the headset's logs a [`HeadsetMessage::Log`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogStream {
    /// `logcat` of the OpenLink app's process (an app only sees its own): OpenLink itself and
    /// the system libraries in it (OpenXR runtime, decoder, AAudio).
    Logcat,
    /// The headset's system properties (`getprop`): model, Horizon OS build and so on.
    Properties,
}

/// Largest `text` of a [`HeadsetMessage::Log`], so the datagram stays under [`MAX_DATAGRAM`].
pub const MAX_LOG_TEXT: usize = 1200;
/// The headset stops sending its log if the server has not repeated
/// [`ServerMessage::LogCapture`] for this long (the desktop app was closed mid-capture).
pub const LOG_CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Cumulative video counters of the headset's current session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadsetVideoStats {
    /// Frames that arrived complete.
    pub frames: u64,
    /// Frames missing datagrams (lost on the network).
    pub lost_frames: u64,
    /// Complete frames thrown away while waiting for an IDR after a loss.
    pub dropped_frames: u64,
    /// Complete frames dropped because the decoder fell behind.
    pub decoder_overflows: u64,
    /// Data shards (datagrams' worth of frame data) of the frames that arrived or were given
    /// up, and how many were missing ([`video::ReassemblyStats`]): the loss the parity covers.
    pub shards: u64,
    pub shards_lost: u64,
    /// Frames rebuilt from parity.
    pub recovered_frames: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    Welcome(StreamConfig),
    /// `t0` = server send time, server clock.
    ClockPing {
        t0: i64,
    },
    Haptics(HapticPulse),
    /// The desktop app is gathering logs for a bug report: while `active`, repeated every
    /// second, the headset streams its own log back ([`HeadsetMessage::Log`]).
    LogCapture {
        active: bool,
    },
    Disconnect,
}

// ------------------------------------------------------------------------------------------------
// server <-> SteamVR driver (loopback)
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToDriver {
    /// The headset, with `eye_width`/`eye_height` replaced by the render size SteamVR should
    /// recommend: the encoded per-eye size enlarged for the lens ([`HeadsetInfo::render_size`]).
    HeadsetConnected(HeadsetInfo),
    HeadsetDisconnected,
    /// `sample.sample_time_ns` has already been converted to the PC monotonic clock
    /// ([`time::monotonic_ns`]).
    Tracking(TrackingSample),
    Battery(Batteries),
    Controllers([Option<ControllerModel>; 2]),
    /// Measured time from `Present` to photons on the headset. SteamVR predicts poses this far
    /// past vsync, so what the user sees matches where things are when they see it.
    PhotonLatency {
        seconds: f32,
    },
    /// Pace SteamVR's vsync to this period (the headset display's measured one).
    DisplayPeriod {
        period_ns: i64,
    },
    /// Shift SteamVR's vsync once by this much (+ = later).
    VsyncShift {
        shift_ns: i64,
    },
    /// The headset's boundary, given to SteamVR as its play area.
    PlayArea(PlayArea),
    /// The desktop app's settings that the driver carries out. Sent again with every heartbeat
    /// of the driver's, so a lost datagram or a restarted SteamVR does not matter.
    Settings(DriverSettings),
}

/// See [`ToDriver::Settings`]. The defaults are what the driver does until it is told.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverSettings {
    pub prediction: PredictionMode,
    /// Whether SteamVR's motion smoothing may act at all. Off, the driver ignores SteamVR's
    /// setting for it (on by default there); on, it follows SteamVR's choice for each game.
    pub motion_smoothing: bool,
}

/// How the driver has controllers carried on from their last measurement to the moment the user
/// sees them. The head is not affected.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PredictionMode {
    /// As Meta's Link does (`openlink-tracking`'s `swing.rs`).
    #[default]
    OculusLink,
    /// As the first 0.2.0 release did: a shorter way, along the arc of the swing, braking with
    /// the hand (`precise.rs`).
    Precise,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FromDriver {
    /// Sent periodically so the server knows the driver is alive and where to send.
    Heartbeat,
    Haptics(HapticPulse),
    /// The refresh rate was changed in SteamVR's video settings: stream at `hz` from now on,
    /// as if it had been picked in the desktop app.
    RefreshRate {
        hz: f32,
    },
    /// What the driver sees of SteamVR, sent every second for the desktop app's statistics.
    Stats(DriverStats),
}

/// SteamVR's side of the stream over the last second, as the driver sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DriverStats {
    /// Frames SteamVR's compositor presented per second.
    pub presents_per_s: f32,
    /// Presents per second whose streamed layer was a new picture from the game (or SteamVR),
    /// and those that repeated the last one (the game missed the frame).
    pub new_frames_per_s: f32,
    pub repeated_frames_per_s: f32,
    /// Frames handed to the encoder per second.
    pub frames_to_encoder_per_s: f32,
    /// Presents per second that found every texture still held by the encoder.
    pub starved_per_s: f32,
    /// Whether the driver holds the compositor until vsync (it would run unpaced otherwise).
    pub pacing_compositor: bool,
    /// The running application's throttling (frames skipped per frame), from SteamVR's
    /// per-app video settings or for motion smoothing.
    pub throttle: u32,
    /// Motion smoothing holds the game at half rate.
    pub motion_smoothing: bool,
    /// SteamVR's own frame timing, when it reports any (`IVRServerDriverHost::GetFrameTimings`).
    pub game: Option<GameTiming>,
}

/// SteamVR's per-frame timing, averaged over the last second, and its frame counts there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GameTiming {
    /// The game's GPU time per frame.
    pub game_gpu_ms: f32,
    /// Time between the game's frames (its CPU frame time when it is the bottleneck).
    pub game_frame_interval_ms: f32,
    /// From the game asking for poses to its frame being ready: what the game adds to latency.
    pub game_latency_ms: f32,
    /// SteamVR's compositor, per frame.
    pub compositor_gpu_ms: f32,
    pub compositor_cpu_ms: f32,
    /// Frames SteamVR timed, and of those the ones it reprojected. Its dropped and mispresented
    /// counts are left out: with the driver's virtual vsync they exceed the frames presented
    /// even while the game delivers every frame (4326 dropped of 2561 presents in 30 s of Beat
    /// Saber at 90 Hz, every frame new), so the driver's own count of repeated pictures
    /// ([`DriverStats::repeated_frames_per_s`]) is the one to trust.
    pub frames: u32,
    pub reprojected: u32,
}

// ------------------------------------------------------------------------------------------------
// Framing
// ------------------------------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("datagram too short")]
    TooShort,
    #[error("bad magic")]
    BadMagic,
    #[error("protocol version mismatch: peer {peer}, ours {PROTOCOL_VERSION}")]
    Version { peer: u16 },
    #[error("payload: {0}")]
    Payload(#[from] postcard::Error),
}

const HEADER_LEN: usize = 6;

pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    // Serialising our own plain-data types into a Vec cannot fail.
    postcard::to_io(msg, &mut out).expect("postcard serialisation into Vec");
    out
}

pub fn decode<T: DeserializeOwned>(buf: &[u8]) -> Result<T, DecodeError> {
    if buf.len() < HEADER_LEN {
        return Err(DecodeError::TooShort);
    }
    if buf[..4] != MAGIC {
        return Err(DecodeError::BadMagic);
    }
    let peer = u16::from_le_bytes([buf[4], buf[5]]);
    if peer != PROTOCOL_VERSION {
        return Err(DecodeError::Version { peer });
    }
    Ok(postcard::from_bytes(&buf[HEADER_LEN..])?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_size_is_relative_to_the_render_size() {
        let info = |model: &str| HeadsetInfo {
            model: model.into(),
            serial: String::new(),
            eye_width: 1680,
            eye_height: 1760,
            refresh_rates: vec![90.0],
            current_refresh_rate: 90.0,
            ipd_m: 0.063,
            fov: [Fov { angle_left: -0.9, angle_right: 0.8, angle_up: 0.8, angle_down: -0.9 }; 2],
            decoders: vec![Codec::H265],
        };
        for model in ["Meta Quest 3", "Meta Quest 3S", "Oculus Quest2", "Unknown HMD"] {
            let i = info(model);
            assert_eq!(i.encoded_size(100), i.render_size(), "{model}");
            let (w, h) = i.render_size();
            assert_eq!(i.encoded_size(50), ((w / 2) & !1, (h / 2) & !1), "{model}");
        }
        // Unknown lens: the recommended size, as it is.
        assert_eq!(info("Unknown HMD").encoded_size(100), (1680, 1760));
    }

    /// Quest 3, as its runtime reports it.
    fn quest3() -> HeadsetInfo {
        let left = Fov { angle_left: -0.942_477_76, angle_right: 0.698_131_7, angle_up: 0.767_944_9, angle_down: -0.959_931_1 };
        HeadsetInfo {
            model: "Meta Quest 3".into(),
            serial: String::new(),
            eye_width: 1680,
            eye_height: 1760,
            refresh_rates: vec![90.0],
            current_refresh_rate: 90.0,
            ipd_m: 0.063,
            fov: [left, Fov { angle_left: -left.angle_right, angle_right: -left.angle_left, ..left }],
            decoders: vec![Codec::H265],
        }
    }

    #[test]
    fn every_setting_gives_a_decodable_picture() {
        let info = quest3();
        for center in (50..=150).step_by(5) {
            for band in (20..=100).step_by(5) {
                let s = info.stream_size(center, band);
                let (w, h) = s.coded_eye_size();
                // The rounding of every encoder in use: 16 to 64 pixels.
                for align in [16, 32, 64] {
                    let (w, h) = ((2 * w).next_multiple_of(align), h.next_multiple_of(align));
                    assert!(w <= 8192 && h <= 8192 && w * h <= 8192 * 4320, "{center}% {band}%: {w}x{h}");
                }
                // The band is still exact: the picture was not shrunk after it was squeezed.
                assert_eq!(s.eye, info.encoded_size(s.center_percent), "{center}% {band}%");
                assert!(s.foveation.is_none_or(|f| (f.full[0], f.full[1]) == s.eye), "{center}% {band}%");
                assert!(s.center_percent <= center);
                // Lowered no further than needed.
                assert!(s.center_percent == center || info.stream_size(s.center_percent + 1, band) == s, "{center}% {band}%");
            }
        }
    }

    #[test]
    fn settings_that_fit_are_used_as_they_are() {
        let info = quest3();
        for (center, band) in [(100, 25), (100, 100), (150, 25), (150, 50), (50, 20)] {
            let s = info.stream_size(center, band);
            assert_eq!((s.center_percent, s.eye), (center, info.encoded_size(center)), "{center}% {band}%");
        }
    }

    #[test]
    fn a_picture_too_large_to_decode_is_lowered() {
        // A tester's stream went dark at this setting: 4330x4678 coded per eye.
        let info = quest3();
        let full = info.encoded_size(150);
        let asked = foveation::Foveation::new(0.85, &info.fov, full).unwrap().coded_eye_size();
        assert_eq!(asked, (4330, 4678));
        assert!(!decodable(asked));
        let s = info.stream_size(150, 85);
        assert!((130..150).contains(&s.center_percent), "{s:?}");
        // Within 8192x8192 the decoder's block count still counts.
        assert!(!decodable((4096, 4424)));
        assert!(decodable((4096, 4288)));
    }

    #[test]
    fn steamvr_model_names() {
        assert_eq!(hmd_model_number("Oculus Quest2"), "Miramar");
        assert_eq!(hmd_model_number("Meta Quest 3"), "Meta Quest 3");
        assert_eq!(hmd_model_number("Meta Quest 3S"), "Meta Quest 3S");
        assert_eq!(hmd_model_number("Meta Quest Pro"), "Meta Quest Pro");
        let profile = |p: &str, hmd: &str| ControllerModel::from_interaction_profile(p, hmd);
        assert_eq!(profile("/interaction_profiles/meta/touch_controller_plus", "Oculus Quest2"), Some(ControllerModel::QuestPlus));
        assert_eq!(profile("/interaction_profiles/facebook/touch_controller_pro", "Meta Quest 3"), Some(ControllerModel::QuestPro));
        assert_eq!(profile("/interaction_profiles/oculus/touch_controller", "Meta Quest 3S"), Some(ControllerModel::QuestPlus));
        assert_eq!(profile("/interaction_profiles/oculus/touch_controller", "Oculus Quest2"), Some(ControllerModel::Quest2));
        assert_eq!(profile("/interaction_profiles/ext/hand_interaction_ext", "Meta Quest 3"), None);
    }

    #[test]
    fn quest3_offers_high_refresh_rates() {
        let info = |model: &str| HeadsetInfo {
            model: model.into(),
            serial: String::new(),
            eye_width: 1680,
            eye_height: 1760,
            refresh_rates: vec![90.0],
            current_refresh_rate: 90.0,
            ipd_m: 0.063,
            fov: [Fov { angle_left: -0.9, angle_right: 0.8, angle_up: 0.8, angle_down: -0.9 }; 2],
            decoders: vec![Codec::H265],
        };
        assert_eq!(info("Meta Quest 3").high_refresh_rates(), &[144.0, 165.0, 207.0, 240.0]);
        assert!(info("Meta Quest 3S").high_refresh_rates().is_empty());
        assert!(info("Meta Quest 2").high_refresh_rates().is_empty());
    }

    #[test]
    fn render_size_corrects_for_the_lens() {
        // A Quest 3's FOV as its runtime reports it (left eye; the right mirrors it).
        let deg = |d: f32| d.to_radians();
        let left = Fov { angle_left: deg(-54.0), angle_right: deg(40.0), angle_up: deg(44.0), angle_down: deg(-55.0) };
        let right = Fov { angle_left: -left.angle_right, angle_right: -left.angle_left, ..left };
        let info = |model: &str| HeadsetInfo {
            model: model.into(),
            serial: String::new(),
            eye_width: 1680,
            eye_height: 1760,
            refresh_rates: vec![90.0],
            current_refresh_rate: 90.0,
            ipd_m: 0.063,
            fov: [left, right],
            decoders: vec![Codec::H265],
        };
        let q3 = info("Meta Quest 3");
        let (w, h) = q3.render_size();
        assert!((3150..3200).contains(&w) && (3400..3460).contains(&h), "{w}x{h}");
        assert!(w % 2 == 0 && h % 2 == 0);
        // Unknown lens: the recommended size, unenlarged.
        assert_eq!(info("Unknown HMD").render_size(), (1680, 1760));
    }

    fn motion() -> Motion {
        Motion {
            pose: Pose {
                position: [0.1, 1.6, -0.2],
                orientation: [0.0, 0.0, 0.0, 1.0],
            },
            linear_velocity: [1.0, 0.0, 0.0],
            angular_velocity: [0.0, 6.0, 0.0],
            flags: MotionFlags::ALL,
        }
    }

    #[test]
    fn tracking_roundtrip_fits_in_one_datagram() {
        let ctrl = ControllerState {
            motion: motion(),
            input: ControllerInput::default(),
        };
        let msg = HeadsetMessage::Tracking {
            seq: 42,
            sample: TrackingSample {
                sample_time_ns: 123_456_789,
                hmd: motion(),
                controllers: [Some(ctrl), Some(ctrl)],
            },
        };
        let bytes = encode(&msg);
        assert!(bytes.len() < MAX_DATAGRAM, "{} bytes", bytes.len());
        assert_eq!(decode::<HeadsetMessage>(&bytes).unwrap(), msg);
    }

    #[test]
    fn pose_from_matrix() {
        // 90 degrees about +Y: x -> -z.
        let m = [[0.0, 0.0, 1.0, 1.0], [0.0, 1.0, 0.0, 2.0], [-1.0, 0.0, 0.0, 3.0]];
        let p = Pose::from_matrix34(&m);
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let expected = [0.0, h, 0.0, h];
        assert!(p.orientation.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1e-6), "{p:?}");
        assert_eq!(p.position, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn rejects_other_versions() {
        let mut bytes = encode(&FromDriver::Heartbeat);
        bytes[4] = bytes[4].wrapping_add(1);
        assert!(matches!(
            decode::<FromDriver>(&bytes),
            Err(DecodeError::Version { .. })
        ));
    }
}
