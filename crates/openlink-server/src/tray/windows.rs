//! The tray icon in Windows' notification area, on a thread of its own: Windows sends its
//! clicks to a window, and the main thread's belong to the GUI and come and go.

use super::{Control, OPEN, QUIT};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

/// The icon's messages to its window.
const CLICKED: u32 = WM_APP + 1;
/// The menu's entries.
const ID_OPEN: usize = 1;
const ID_QUIT: usize = 2;
/// The program's icon as `build.rs` (winresource) numbers it.
const ICON_RESOURCE: usize = 1;

pub struct Icon {
    /// The hidden window's handle.
    window: isize,
    shown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// What the window's messages are handled with, on its thread.
struct Handler {
    control: Arc<Control>,
    shown: Arc<AtomicBool>,
    icon: HICON,
    /// Broadcast when Explorer (re)starts, with an empty notification area; also when the display
    /// scaling changes, with the icons still there.
    taskbar_created: u32,
}

thread_local!(static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) });

impl Icon {
    pub fn new(control: Arc<Control>) -> Result<Self, String> {
        let shown = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let thread = {
            let shown = shown.clone();
            std::thread::Builder::new()
                .name("tray".into())
                .spawn(move || match create(control, shown) {
                    Ok(window) => {
                        let _ = tx.send(Ok(window.0 as isize));
                        run();
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                    }
                })
                .map_err(|e| e.to_string())?
        };
        let window = rx.recv().map_err(|e| e.to_string())??;
        Ok(Self { window, shown, thread: Some(thread) })
    }

    pub fn shown(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }
}

impl Drop for Icon {
    fn drop(&mut self) {
        // Taken away by its own thread; left alone, it would stay until the mouse passes over it.
        // SAFETY: plain call; the window lives until its thread handles this.
        let _ = unsafe { PostMessageW(Some(HWND(self.window as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Lets any program come to the front once, in place of this one, which the user just started.
pub fn allow_foreground() {
    // SAFETY: plain call; failing leaves the other window's taskbar button flashing instead.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

/// Makes the hidden window and the icon.
fn create(control: Arc<Control>, shown: Arc<AtomicBool>) -> windows::core::Result<HWND> {
    // SAFETY: the strings and structures outlive the calls that read them.
    unsafe {
        let instance = HINSTANCE::from(GetModuleHandleW(None)?);
        // At the size of the notification area, so Windows does not scale a larger one down.
        let (w, h) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        let icon = LoadImageW(Some(instance), PCWSTR(ICON_RESOURCE as *const u16), IMAGE_ICON, w, h, LR_DEFAULTCOLOR)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("OpenLinkTray"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(windows::core::Error::from_thread());
        }
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        HANDLER.set(Some(Handler { control, shown, icon: HICON(icon.0), taskbar_created }));
        // Never shown. Not a message-only window: those miss the `TaskbarCreated` broadcast.
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class.lpszClassName,
            w!("OpenLink tray"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )?;
        HANDLER.with_borrow(|h| h.as_ref().unwrap().add(window));
        Ok(window)
    }
}

fn run() {
    let mut msg = MSG::default();
    // SAFETY: the message is written before it is read; ends with `WM_QUIT` (0) or an error (-1).
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn notify_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: window, uID: 1, ..Default::default() }
}

impl Handler {
    fn add(&self, window: HWND) {
        let mut data = notify_data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = CLICKED;
        data.hIcon = self.icon;
        for (to, from) in data.szTip.iter_mut().zip("OpenLink".encode_utf16()) {
            *to = from;
        }
        // It cannot be added twice: if it is there already, changing it (to the same) works.
        // SAFETY: the structure is complete and outlives the calls.
        let added = unsafe {
            Shell_NotifyIconW(NIM_ADD, &data).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &data).as_bool()
        };
        if !added {
            // `TaskbarCreated` follows if Explorer is still starting.
            log::warn!("the tray icon could not be added; closing the window quits OpenLink until it is there");
        }
        self.shown.store(added, Ordering::Release);
    }
}

/// Shows the menu at the mouse and does what is picked.
fn menu(window: HWND, control: &Control) {
    // SAFETY: the menu is destroyed here, and the strings outlive the calls.
    let picked = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, &HSTRING::from(OPEN));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, &HSTRING::from(QUIT));
        // Bold: what a click on the icon does.
        let _ = SetMenuDefaultItem(menu, ID_OPEN as u32, 0);
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Without these two (documented with TrackPopupMenu) the menu stays open when the user
        // clicks elsewhere.
        let _ = SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let picked = TrackPopupMenu(menu, flags, at.x, at.y, None, window, None).0 as usize;
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        picked
    };
    match picked {
        ID_OPEN => control.open(),
        ID_QUIT => control.quit(),
        _ => {}
    }
}

extern "system" fn window_proc(window: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        CLICKED => {
            // Not borrowed while the menu is open: that handles messages, too.
            let control = HANDLER.with_borrow(|h| h.as_ref().map(|h| h.control.clone()));
            match (lparam.0 as u32, control) {
                (WM_LBUTTONUP, Some(control)) => control.open(),
                (WM_RBUTTONUP, Some(control)) => menu(window, &control),
                _ => {}
            }
            return LRESULT(0);
        }
        WM_DESTROY => {
            // SAFETY: plain calls on the window's own thread.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(window));
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    HANDLER.with_borrow(|h| {
        if let Some(h) = h.as_ref().filter(|h| msg == h.taskbar_created) {
            h.add(window);
        }
    });
    // SAFETY: the message as it came.
    unsafe { DefWindowProcW(window, msg, wparam, lparam) }
}
