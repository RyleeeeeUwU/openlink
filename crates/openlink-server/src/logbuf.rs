//! Keeps the app's recent log lines for the statistics window, besides writing them to the
//! terminal as `env_logger` always did (on Windows the app has no terminal of its own, so the
//! window is where they can be read).
//!
//! While logs are being gathered for a bug report (`logcapture`), every line also goes to the
//! capture's file, with OpenLink's own `debug` lines added whatever `RUST_LOG` says.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Lines kept; older ones are dropped.
const CAPACITY: usize = 2000;

#[derive(Debug, Clone)]
pub struct Line {
    pub time: String,
    pub level: log::Level,
    pub target: String,
    pub message: String,
}

struct Buffer {
    lines: VecDeque<Line>,
    /// Lines ever added, so a reader can tell whether anything changed.
    added: u64,
}

static BUFFER: Mutex<Buffer> = Mutex::new(Buffer { lines: VecDeque::new(), added: 0 });

/// The capture's file, while logs are gathered ([`start_capture`]).
static CAPTURE: Mutex<Option<std::io::BufWriter<std::fs::File>>> = Mutex::new(None);
static CAPTURING: AtomicBool = AtomicBool::new(false);
/// `RUST_LOG`'s level, to go back to after a capture.
static MAX_LEVEL: OnceLock<log::LevelFilter> = OnceLock::new();

/// What a capture records: OpenLink's own lines down to `debug`, everyone else's (eframe,
/// winit...) down to `info`, as they are chatty below that.
fn captured(m: &log::Metadata) -> bool {
    m.level() <= log::Level::Info || (m.level() <= log::Level::Debug && m.target().starts_with("openlink"))
}

struct Logger {
    inner: env_logger::Logger,
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata) || (CAPTURING.load(Ordering::Relaxed) && captured(metadata))
    }

    fn log(&self, record: &log::Record) {
        if CAPTURING.load(Ordering::Relaxed) && captured(record.metadata()) {
            let mut c = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = c.as_mut() {
                let _ = writeln!(
                    f,
                    "{} {:5} [{}] {}",
                    local_date_time(),
                    record.level(),
                    record.target(),
                    record.args()
                );
            }
        }
        if !self.inner.matches(record) {
            return;
        }
        self.inner.log(record);
        let line = Line {
            time: local_time(),
            level: record.level(),
            target: record.target().to_string(),
            message: record.args().to_string(),
        };
        let mut b = BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        if b.lines.len() == CAPACITY {
            b.lines.pop_front();
        }
        b.lines.push_back(line);
        b.added += 1;
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// Installs the logger: `RUST_LOG` as before, `info` by default.
pub fn init() {
    let inner = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).build();
    let max = inner.filter();
    if log::set_boxed_logger(Box::new(Logger { inner })).is_ok() {
        let _ = MAX_LEVEL.set(max);
        log::set_max_level(max);
    }
}

/// Starts writing every log line (and OpenLink's `debug` ones) to `file` as well, the lines
/// kept so far first, under a heading.
pub fn start_capture(mut file: std::io::BufWriter<std::fs::File>) {
    let (lines, _) = snapshot();
    let _ = writeln!(file, "==== the last {} lines before gathering started (today, local time) ====", lines.len());
    for l in &lines {
        let _ = writeln!(file, "{} {:5} [{}] {}", l.time, l.level, l.target, l.message);
    }
    let _ = writeln!(file, "==== gathering started {} ====", local_date_time());
    *CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    CAPTURING.store(true, Ordering::Relaxed);
    log::set_max_level(log::max_level().max(log::LevelFilter::Debug));
}

/// Stops [`start_capture`]'s copy and closes its file.
pub fn stop_capture() {
    CAPTURING.store(false, Ordering::Relaxed);
    log::set_max_level(*MAX_LEVEL.get().unwrap_or(&log::LevelFilter::Info));
    if let Some(mut f) = CAPTURE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = writeln!(f, "==== gathering stopped {} ====", local_date_time());
        let _ = f.flush();
    }
}

/// The kept lines, and how many lines were ever added.
pub fn snapshot() -> (Vec<Line>, u64) {
    let b = BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    (b.lines.iter().cloned().collect(), b.added)
}

/// Lines ever added (cheap; to tell whether [`snapshot`] would show anything new).
pub fn added() -> u64 {
    BUFFER.lock().unwrap_or_else(|e| e.into_inner()).added
}

pub fn clear() {
    BUFFER.lock().unwrap_or_else(|e| e.into_inner()).lines.clear();
}

/// "HH:MM:SS.mmm", local time, to compare with SteamVR's own logs.
fn local_time() -> String {
    let t = LocalTime::now();
    format!("{:02}:{:02}:{:02}.{:03}", t.hour, t.minute, t.second, t.millisecond)
}

/// "YYYY-MM-DD HH:MM:SS.mmm", local time.
pub fn local_date_time() -> String {
    let t = LocalTime::now();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millisecond
    )
}

/// The local date and time, from the platform (Rust's standard library has no time zones).
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub millisecond: u16,
}

impl LocalTime {
    pub fn now() -> Self {
        #[cfg(windows)]
        {
            // SAFETY: no arguments; returns the local time by value.
            let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
            LocalTime {
                year: t.wYear,
                month: t.wMonth as u8,
                day: t.wDay as u8,
                hour: t.wHour as u8,
                minute: t.wMinute as u8,
                second: t.wSecond as u8,
                millisecond: t.wMilliseconds,
            }
        }
        #[cfg(target_os = "linux")]
        {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            let secs = now.as_secs() as libc::time_t;
            // SAFETY: zeroed tm is valid; localtime_r fills it from a valid time_t.
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            unsafe { libc::localtime_r(&secs, &mut tm) };
            LocalTime {
                year: (tm.tm_year + 1900) as u16,
                month: (tm.tm_mon + 1) as u8,
                day: tm.tm_mday as u8,
                hour: tm.tm_hour as u8,
                minute: tm.tm_min as u8,
                second: tm.tm_sec as u8,
                millisecond: now.subsec_millis() as u16,
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            LocalTime::default()
        }
    }
}
