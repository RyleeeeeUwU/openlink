//! The tray icon as a StatusNotifierItem, over D-Bus.

use super::{Control, OPEN, QUIT};
use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::MenuItem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Icon {
    handle: ksni::blocking::Handle<Item>,
    shown: Arc<AtomicBool>,
}

struct Item {
    control: Arc<Control>,
    shown: Arc<AtomicBool>,
    icon: ksni::Icon,
}

impl Icon {
    pub fn new(control: Arc<Control>) -> Result<Self, String> {
        let png = include_bytes!("../../../../assets/icon.png");
        let image = eframe::icon_data::from_png_bytes(png).map_err(|e| e.to_string())?;
        // RGBA to ARGB, as the specification has it.
        let data = image.rgba.chunks_exact(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        let icon = ksni::Icon { width: image.width as i32, height: image.height as i32, data };
        let shown = Arc::new(AtomicBool::new(true));
        let item = Item { control, shown: shown.clone(), icon };
        // "Available": a desktop without a tray now may have one later (its panel starting after
        // OpenLink, the GNOME extension switched on). Until then `watcher_offline` says so.
        let handle = item.assume_sni_available(true).spawn().map_err(|e| e.to_string())?;
        Ok(Self { handle, shown })
    }

    pub fn shown(&self) -> bool {
        self.shown.load(Ordering::Acquire) && !self.handle.is_closed()
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        self.handle.shutdown().wait();
    }
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "openlink".into()
    }

    fn title(&self) -> String {
        "OpenLink".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![self.icon.clone()]
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "OpenLink".into(), ..Default::default() }
    }

    /// A click on the icon.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.control.open();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: OPEN.into(),
                activate: Box::new(|item: &mut Self| item.control.open()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: QUIT.into(),
                activate: Box::new(|item: &mut Self| item.control.quit()),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        log::info!("the desktop has a tray: closing the window keeps OpenLink running there");
        self.shown.store(true, Ordering::Release);
    }

    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        log::info!("the desktop has no tray (on GNOME, the AppIndicator extension adds one), so closing the window quits OpenLink: {reason:?}");
        self.shown.store(false, Ordering::Release);
        // Keep waiting for one.
        true
    }
}
