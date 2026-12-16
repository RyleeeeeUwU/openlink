//! Shared state for the in-headset game launcher.
//!
//! The tracking thread reads the controller and writes the navigation edges; the render loop
//! owns the selection (it knows the shortcut list) and the launched id; the client thread takes
//! the launch request and sends it to the PC.

use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct Launcher {
    pub open: bool,
    pub selected: usize,
    /// Stick steps since the render loop last read them: +1 is down the list.
    pub navigate: i32,
    /// The trigger was pressed since the render loop last read it.
    pub activate: bool,
    /// Chosen by the render loop, sent by the client thread.
    pub pending_launch: Option<u32>,
    /// Edge detection, owned by the tracking thread.
    pub(crate) menu_down: bool,
    pub(crate) trigger_down: bool,
    pub(crate) stick_dir: i32,
    /// When the menu button was last pressed, to tell a single from a double click.
    pub(crate) last_menu: Option<std::time::Instant>,
}

pub type LauncherRef = Arc<Mutex<Launcher>>;
