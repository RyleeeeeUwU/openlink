//! User settings, persisted as JSON in the platform config dir.

use openlink_protocol::{Codec, DriverSettings, PredictionMode, Sharpening};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecPreference {
    /// Best codec both the server and the headset decoder support (AV1 > HEVC > H.264).
    Auto,
    Fixed(Codec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionMode {
    /// Headset reaches the PC over the LAN.
    WiFi,
    /// USB cable only: Horizon OS's USB network link, and with [`Settings::usb_adb`] also a tunnel
    /// over `adb reverse` (`usb.rs`); headsets on the LAN are ignored. Applies on Save, live.
    Usb,
    /// A dedicated Wi-Fi network the PC hosts on one of its own wireless cards (`hotspot`):
    /// the headset joins "OpenLink streaming" and streams to the PC directly, with no router
    /// in between; headsets on other networks are ignored. The hotspot runs only while this
    /// mode is selected and OpenLink is open. Applies on Save. Windows only for now
    /// ([`crate::hotspot::SUPPORTED`]).
    Hotspot,
}

/// The band the hotspot runs on. Only 5 and 6 GHz: 2.4 GHz has neither the width nor the
/// quiet for a stream of hundreds of megabits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotspotBand {
    FiveGHz,
    /// Wi-Fi 6E: needs a 6E card in the PC (and a Quest 3 or 3S); WPA3 only, by the standard.
    SixGHz,
}

impl HotspotBand {
    pub fn label(self) -> &'static str {
        match self {
            HotspotBand::FiveGHz => "5 GHz",
            HotspotBand::SixGHz => "6 GHz",
        }
    }
}

/// The desktop window's colour scheme. The pride themes are dark, tinted with each flag's
/// colours; their status dots fade through the flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    Dark,
    Light,
    Transgender,
    Lesbian,
    Gay,
    Bisexual,
    Pansexual,
    Asexual,
    Aromantic,
    Nonbinary,
    Genderfluid,
    Intersex,
    Genderqueer,
    Femboy,
}

impl Theme {
    pub const ALL: [Theme; 14] = [
        Theme::Dark,
        Theme::Light,
        Theme::Transgender,
        Theme::Lesbian,
        Theme::Gay,
        Theme::Bisexual,
        Theme::Pansexual,
        Theme::Asexual,
        Theme::Aromantic,
        Theme::Nonbinary,
        Theme::Genderfluid,
        Theme::Intersex,
        Theme::Genderqueer,
        Theme::Femboy,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Theme::Dark => "Dark",
            Theme::Light => "Light",
            Theme::Transgender => "Transgender",
            Theme::Lesbian => "Lesbian",
            Theme::Gay => "Gay (rainbow)",
            Theme::Bisexual => "Bisexual",
            Theme::Pansexual => "Pansexual",
            Theme::Asexual => "Asexual",
            Theme::Aromantic => "Aromantic",
            Theme::Nonbinary => "Nonbinary",
            Theme::Genderfluid => "Genderfluid",
            Theme::Intersex => "Intersex",
            Theme::Genderqueer => "Genderqueer",
            Theme::Femboy => "Femboy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub codec: CodecPreference,
    /// With `adaptive_bitrate`, the most the stream uses; otherwise what it uses.
    pub bitrate_mbps: u32,
    /// Lower the bitrate while the network loses or queues datagrams, and raise it again
    /// when it recovers (`abr.rs`). Applies live.
    pub adaptive_bitrate: bool,
    /// Send parity with every frame so the headset rebuilds lost datagrams instead of waiting
    /// for the next IDR ([`openlink_protocol::fec`]). Applies live.
    pub error_correction: bool,
    /// Encoded density at the centre of view, in percent of SteamVR's 100% render size (the
    /// panel enlarged for the lens, [`openlink_protocol::HeadsetInfo::encoded_size`]): 100 is
    /// 1:1. Applies live; SteamVR's render size does not depend on it. (Replaces
    /// `resolution_percent`, which was relative to the panel, so 100 there meant 0.65x here; an
    /// old value is ignored rather than reinterpreted.)
    pub center_resolution_percent: u32,
    /// Foveated encoding: percent of each eye's width and height, around the lens's center,
    /// encoded at full resolution; outside it resolution falls off to a quarter at the edges
    /// ([`openlink_protocol::foveation`]). 100 turns it off. Applies live. (Replaces
    /// `foveation_percent`: the same fraction of a 1.54x larger picture codes 2.4x the pixels,
    /// so an old value is not carried over either.)
    pub foveation_band_percent: u32,
    /// The headset compositor's sharpening. Applies live.
    pub sharpening: Sharpening,
    pub refresh_rate: f32,
    /// Let SteamVR's motion smoothing act: a game that cannot keep up runs at half rate, and the
    /// frames in between are synthesized. Off by default, because it changes how a game that only
    /// just misses its frames feels. Applies live.
    pub motion_smoothing: bool,
    /// How controllers are predicted. Applies live.
    pub prediction: PredictionMode,
    pub connection: ConnectionMode,
    /// USB cable mode: also accept a headset through ADB (developer mode) when the USB network
    /// link does not come up. Off, `adb` is never run for the connection and nothing listens
    /// for its tunnel. Applies live.
    pub usb_adb: bool,
    /// Offer an "OpenLink" output device whose sound plays in the headset.
    pub speakers: bool,
    /// Offer an "OpenLink" microphone fed by the headset's.
    pub microphone: bool,
    /// Windows: the output device the headset's microphone plays into, by (part of) its name,
    /// when it should not be Steam Streaming Microphone's (`audio::install`): a virtual audio
    /// cable such as VB-CABLE's "CABLE Input", whose other end applications record from. Empty,
    /// or naming no device that exists, means Steam Streaming Microphone.
    pub microphone_device: String,
    /// Hotspot mode: the band the PC's hotspot uses.
    pub hotspot_band: HotspotBand,
    /// Hotspot mode: the wireless card that hosts it, by the id [`crate::hotspot::adapters`]
    /// gives (Windows: the adapter's GUID; Linux: the interface name). Empty, or naming no
    /// card that exists, means the first one.
    pub hotspot_adapter: String,
    /// Hotspot mode: the network's password, shown in the window so it can be typed on the
    /// headset. Made once (see [`Settings::load`]) and kept, so the headset remembers the
    /// network.
    pub hotspot_password: String,
    /// The desktop window's colour scheme.
    pub theme: Theme,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            codec: CodecPreference::Auto,
            bitrate_mbps: 200,
            adaptive_bitrate: true,
            error_correction: true,
            // The centre 1:1 with SteamVR's 100% (Quest 3: 3172x3428 per eye at full resolution)...
            center_resolution_percent: 100,
            // ...and the periphery squeezed so the coded picture stays affordable (Quest 3:
            // 1746x1886 per eye, 6.6 MP for both: about 7.8 ms to encode on an RX 6800, which
            // fits 90 Hz; a 40% band's 8.9 MP took 10.2 ms and skipped frames).
            foveation_band_percent: 25,
            // What looks best with Link's sharpening, which has the same choices.
            sharpening: Sharpening::Normal,
            refresh_rate: 90.0,
            motion_smoothing: false,
            prediction: PredictionMode::OculusLink,
            // The cable needs no good Wi-Fi, no router and no address, and has the least delay.
            connection: ConnectionMode::Usb,
            // The USB network link does the same without developer mode.
            usb_adb: false,
            speakers: true,
            microphone: true,
            microphone_device: String::new(),
            hotspot_band: HotspotBand::FiveGHz,
            hotspot_adapter: String::new(),
            hotspot_password: String::new(),
            theme: Theme::Dark,
        }
    }
}

impl Settings {
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("openlink").join("settings.json"))
    }

    pub fn load() -> Self {
        let mut s = Self::load_file();
        // The hotspot's password is made on first use and saved at once, so it stays the same
        // from then on (the headset remembers the network with it).
        if s.hotspot_password.len() < 8 {
            s.hotspot_password = new_hotspot_password();
            if let Err(e) = s.save() {
                log::warn!("cannot save the new hotspot password: {e}");
            }
        }
        s
    }

    fn load_file() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| {
                serde_json::from_str(&s)
                    .map_err(|e| log::warn!("ignoring bad settings file: {e}"))
                    .ok()
            })
            .map(|mut s: Self| {
                // A codec this build cannot encode (an older version offered them all) shows as
                // Auto rather than as a selected, disabled entry.
                if let CodecPreference::Fixed(c) = s.codec {
                    if !crate::encoder::CODECS.contains(&c) {
                        s.codec = CodecPreference::Auto;
                    }
                }
                // Hotspot mode saved where it is not offered (Linux, for now) would ignore
                // every headset, with no way in the window to switch it back.
                if s.connection == ConnectionMode::Hotspot && !crate::hotspot::SUPPORTED {
                    s.connection = Settings::default().connection;
                }
                s
            })
            .unwrap_or_default()
    }

    /// The part of them the SteamVR driver carries out.
    pub fn driver(&self) -> DriverSettings {
        DriverSettings { prediction: self.prediction, motion_smoothing: self.motion_smoothing }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(p) = Self::path() else { return Ok(()) };
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(
            p,
            serde_json::to_string_pretty(self).expect("settings serialise"),
        )
    }
}

/// A password that is easy to read off the window and type on the headset's keyboard: ten
/// lowercase letters and digits, without the look-alikes (0/o, 1/l/i). About 51 bits, plenty
/// for a network that exists only while OpenLink runs.
pub fn new_hotspot_password() -> String {
    use std::hash::{BuildHasher, Hasher};
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    // `RandomState` is keyed from the operating system's random number generator; hashing the
    // time and a counter through fresh instances turns that into a random stream without a
    // dependency for it.
    (0..10)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u32(i);
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
            ALPHABET[(h.finish() % ALPHABET.len() as u64) as usize] as char
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn hotspot_password_is_wpa_sized_and_varies() {
        let a = super::new_hotspot_password();
        let b = super::new_hotspot_password();
        assert_eq!(a.len(), 10);
        assert!(a.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        assert_ne!(a, b);
    }

    #[test]
    fn old_settings_without_a_theme_are_dark() {
        let settings: super::Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.theme, super::Theme::Dark);
    }

    /// What the first start of a new installation gets.
    #[test]
    fn a_new_installation_streams_over_the_usb_network_link() {
        let settings = super::Settings::default();
        assert_eq!(settings.connection, super::ConnectionMode::Usb);
        assert!(!settings.usb_adb);
    }

    /// Also what settings saved by an older version get, which had neither.
    #[test]
    fn motion_smoothing_is_off_and_prediction_is_links_by_default() {
        for settings in [super::Settings::default(), serde_json::from_str("{}").unwrap()] {
            assert_eq!(settings.driver(), openlink_protocol::DriverSettings::default());
            assert!(!settings.motion_smoothing);
            assert_eq!(settings.prediction, super::PredictionMode::OculusLink);
        }
    }

    #[test]
    fn sharpening_is_normal_unless_another_one_was_saved() {
        let load = |json: &str| serde_json::from_str::<super::Settings>(json).unwrap().sharpening;
        assert_eq!(load("{}"), super::Sharpening::Normal);
        assert_eq!(load(r#"{"sharpening":"Off"}"#), super::Sharpening::Off);
    }

    /// A saved choice survives the change of the default.
    #[test]
    fn a_saved_connection_is_kept() {
        let settings: super::Settings = serde_json::from_str(r#"{"connection":"WiFi"}"#).unwrap();
        assert_eq!(settings.connection, super::ConnectionMode::WiFi);
    }
}
