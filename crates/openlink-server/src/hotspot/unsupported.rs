//! Platforms without a hotspot backend.

use super::{Adapter, Config, Subnet};
use crate::config::HotspotBand;

pub fn thread_init() {}
pub fn install_exit_handler() {}
pub fn after_exit_request() {}
pub fn cleanup_stale(_marker: &str) {}

pub fn band_supported(_band: HotspotBand) -> bool {
    false
}

pub fn adapters() -> Result<Vec<Adapter>, String> {
    Ok(Vec::new())
}

pub struct Hotspot;

impl Hotspot {
    pub fn start(_cfg: &Config) -> Result<Self, String> {
        Err("not supported on this platform".into())
    }
    pub fn check(&mut self) -> Result<(), String> {
        Ok(())
    }
    pub fn subnet(&self) -> Option<Subnet> {
        None
    }
    pub fn stop(self) {}
}
