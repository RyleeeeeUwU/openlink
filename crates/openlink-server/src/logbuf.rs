//! Keeps the app's recent log lines for the statistics window, besides writing them to the
//! terminal as `env_logger` always did (on Windows the app has no terminal of its own, so the
//! window is where they can be read).

use std::collections::VecDeque;
use std::sync::Mutex;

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

struct Logger {
    inner: env_logger::Logger,
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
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
        log::set_max_level(max);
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
    #[cfg(windows)]
    {
        // SAFETY: no arguments; returns the local time by value.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:02}:{:02}:{:02}.{:03}", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds)
    }
    #[cfg(target_os = "linux")]
    {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let secs = now.as_secs() as libc::time_t;
        // SAFETY: zeroed tm is valid; localtime_r fills it from a valid time_t.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&secs, &mut tm) };
        format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, now.subsec_millis())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        String::new()
    }
}
