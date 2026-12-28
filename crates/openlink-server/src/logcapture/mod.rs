//! "Gather logs": everything needed to debug a problem on a tester's machine, from the moment
//! they press the button to the moment they press it again, packed into one zip archive.
//!
//! While gathering:
//!
//! * OpenLink's own log goes to a file, OpenLink's `debug` lines included (`logbuf`), after the
//!   2000 lines it kept from before;
//! * the status and statistics the window shows are written down once a second;
//! * the headset streams its own `logcat` back over the session (`ServerMessage::LogCapture`;
//!   no developer mode needed), and with `adb` and a headset on USB debugging, the whole
//!   device's `logcat` is recorded too;
//! * crash dumps that appear (Steam's, SteamVR's, Windows') are copied as they appear, as Steam
//!   may upload and delete them.
//!
//! On stop, it adds what was written meanwhile to Steam's and SteamVR's logs (SteamVR's whole,
//! as they start over with each SteamVR run and their beginning says how it started; Steam's
//! own, which only grow, from where they were), the system's logs over the same time
//! (journal, Windows event logs), crash reports, SteamVR's and OpenLink's settings, and a
//! picture of the machine: OS, GPUs and drivers, audio graph, network and Wi-Fi, processes.
//!
//! Everything is written to a staging folder in the cache directory while it runs, so a long
//! capture costs no memory, and zipped into the Downloads folder at the end.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use windows as platform;

/// Other systems: OpenLink's own log and the headset's only.
#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::Cmd;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;
    pub fn log_dirs() -> Vec<(PathBuf, &'static str)> {
        Vec::new()
    }
    pub fn dump_dirs() -> Vec<(PathBuf, &'static str)> {
        Vec::new()
    }
    pub fn settings_files() -> Vec<(PathBuf, &'static str)> {
        Vec::new()
    }
    pub fn steam_roots() -> Vec<PathBuf> {
        Vec::new()
    }
    pub fn openvr_paths() -> Option<PathBuf> {
        None
    }
    pub fn commands(_since: SystemTime, _dir: &Path) -> Vec<Cmd> {
        Vec::new()
    }
    pub fn extra(_dir: &Path, _since: SystemTime, _notes: &mut Vec<String>) {}
    pub fn show_in_folder(_path: &Path) {}
}

use crate::config::Settings;
use crate::session::Status;
use openlink_protocol::LogStream;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Crash dumps larger than this are left out (a full-memory dump of vrserver can be gigabytes;
/// the minidumps that matter are well under).
const MAX_DUMP: u64 = 512 << 20;
/// Log files larger than this are cut to their last this many bytes.
const MAX_LOG: u64 = 256 << 20;
/// How often status is written down and dump folders are looked at.
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);
const DUMP_SCAN_PERIOD: Duration = Duration::from_secs(3);
/// A file modified this long before gathering started still counts as written during it
/// (file times are coarse on some file systems).
const MTIME_SLACK: Duration = Duration::from_secs(2);

/// What the window shows of the capture.
#[derive(Debug, Clone, Default)]
pub enum Phase {
    #[default]
    Idle,
    /// Looking at what exists before gathering starts.
    Starting,
    Gathering { since: Instant },
    /// Collecting the rest and zipping; `step` says what it is on.
    Packing { step: String },
    /// The archive, or why there is none.
    Done(Result<PathBuf, String>),
}

/// The window's handle on log gathering; cheap to clone.
#[derive(Clone)]
pub struct LogCapture {
    inner: Arc<Inner>,
}

struct Inner {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    phase: Mutex<Phase>,
    running: Mutex<Option<Running>>,
    /// The thread that packs, so leaving the app can wait for it.
    packer: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LogCapture {
    pub fn new(status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>) -> Self {
        Self {
            inner: Arc::new(Inner {
                status,
                settings,
                phase: Mutex::new(Phase::Idle),
                running: Mutex::new(None),
                packer: Mutex::new(None),
            }),
        }
    }

    pub fn phase(&self) -> Phase {
        self.inner.phase.lock().unwrap().clone()
    }

    /// Starts gathering, unless it is already busy.
    pub fn start(&self) {
        {
            let mut phase = self.inner.phase.lock().unwrap();
            if matches!(*phase, Phase::Starting | Phase::Gathering { .. } | Phase::Packing { .. }) {
                return;
            }
            *phase = Phase::Starting;
        }
        let inner = self.inner.clone();
        // Looking at the log folders and asking adb for devices can take a moment.
        let spawned = std::thread::Builder::new().name("logcapture-start".into()).spawn(move || {
            let phase = match Running::start(&inner.status) {
                Ok(r) => {
                    *inner.running.lock().unwrap() = Some(r);
                    Phase::Gathering { since: Instant::now() }
                }
                Err(e) => {
                    log::error!("cannot gather logs: {e}");
                    Phase::Done(Err(format!("cannot gather logs: {e}")))
                }
            };
            *inner.phase.lock().unwrap() = phase;
        });
        if let Err(e) = spawned {
            *self.inner.phase.lock().unwrap() = Phase::Done(Err(format!("cannot start gathering logs: {e}")));
        }
    }

    /// Stops gathering and packs the archive in the background.
    pub fn stop(&self) {
        let Some(running) = self.inner.running.lock().unwrap().take() else { return };
        *self.inner.phase.lock().unwrap() = Phase::Packing { step: "stopping".into() };
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new().name("logcapture-pack".into()).spawn(move || {
            let result = running.finish(&inner.settings, &|step: &str| {
                *inner.phase.lock().unwrap() = Phase::Packing { step: step.to_owned() };
            });
            match &result {
                Ok(p) => log::info!("logs saved to {}", p.display()),
                Err(e) => log::error!("could not pack the logs: {e}"),
            }
            *inner.phase.lock().unwrap() = Phase::Done(result);
        });
        match spawned {
            Ok(t) => *self.inner.packer.lock().unwrap() = Some(t),
            Err(e) => *self.inner.phase.lock().unwrap() = Phase::Done(Err(format!("cannot pack the logs: {e}"))),
        }
    }

    /// Forgets the last result (the window's "dismiss").
    pub fn dismiss(&self) {
        let mut phase = self.inner.phase.lock().unwrap();
        if matches!(*phase, Phase::Done(_)) {
            *phase = Phase::Idle;
        }
    }

    /// The app is closing: a capture still running is packed rather than lost, and one being
    /// packed is finished. Returns the archive, if one was made now.
    pub fn finish_on_exit(&self) -> Option<PathBuf> {
        // A capture still starting becomes a running one shortly.
        while matches!(self.phase(), Phase::Starting) {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.stop();
        if let Some(t) = self.inner.packer.lock().unwrap().take() {
            let _ = t.join();
        }
        match self.phase() {
            Phase::Done(Ok(p)) => Some(p),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------------------------------------
// The headset's log, from the session
// ------------------------------------------------------------------------------------------------

/// Whether the session should ask the headset for its log (cheap; read for every loop).
static HEADSET_ACTIVE: AtomicBool = AtomicBool::new(false);
static HEADSET: Mutex<Option<HeadsetLog>> = Mutex::new(None);

struct HeadsetLog {
    logcat: BufWriter<File>,
    properties: BufWriter<File>,
    /// The `seq` expected next, to see lost pieces.
    next_seq: Option<u32>,
    lost: u64,
}

/// Whether logs are being gathered, so the session asks the headset for its own.
pub fn headset_wanted() -> bool {
    HEADSET_ACTIVE.load(Ordering::Relaxed)
}

/// A piece of the headset's log (`HeadsetMessage::Log`).
pub fn headset_log(stream: LogStream, seq: u32, text: &str) {
    let mut guard = HEADSET.lock().unwrap_or_else(|e| e.into_inner());
    let Some(h) = guard.as_mut() else { return };
    match h.next_seq {
        Some(next) if seq > next => {
            let lost = seq - next;
            h.lost += u64::from(lost);
            let _ = writeln!(h.logcat, "[OpenLink: {lost} pieces of the headset's log were lost on the network here]");
        }
        // The headset reconnected (a new socket numbers from 0) or its app restarted.
        Some(next) if seq < next => {
            let _ = writeln!(h.logcat, "[OpenLink: the headset's log starts over here (it reconnected, or its app restarted)]");
        }
        _ => {}
    }
    h.next_seq = Some(seq.wrapping_add(1));
    let out = match stream {
        LogStream::Logcat => &mut h.logcat,
        LogStream::Properties => {
            let _ = writeln!(h.properties, "==== received {} ====", crate::logbuf::local_date_time());
            &mut h.properties
        }
    };
    let _ = out.write_all(text.as_bytes());
}

// ------------------------------------------------------------------------------------------------
// A capture in progress
// ------------------------------------------------------------------------------------------------

struct Running {
    /// The staging folder that becomes the archive.
    dir: PathBuf,
    started: SystemTime,
    started_local: String,
    started_instant: Instant,
    /// Lengths of the log files that only ever grow, when gathering started.
    tails: HashMap<PathBuf, u64>,
    /// Folders of logs to look at on stop, with the folder name they get in the archive.
    log_dirs: Vec<(PathBuf, &'static str)>,
    sampler: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
    /// `adb logcat` per headset on USB debugging.
    adb_logcat: Vec<Child>,
    /// What went wrong along the way, for the archive's README.
    notes: Arc<Mutex<Vec<String>>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop_recording();
    }
}

impl Running {
    fn start(status: &Arc<Mutex<Status>>) -> io::Result<Self> {
        let started = SystemTime::now();
        let started_local = crate::logbuf::local_date_time();
        let base = dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("openlink");
        let dir = base.join(format!("logs-{}", file_stamp()));
        fs::create_dir_all(dir.join("openlink"))?;
        fs::create_dir_all(dir.join("headset"))?;
        log::info!("gathering logs into {}", dir.display());

        // OpenLink's own log.
        crate::logbuf::start_capture(BufWriter::new(File::create(dir.join("openlink").join("openlink.log"))?));

        // The headset's, over the session.
        *HEADSET.lock().unwrap_or_else(|e| e.into_inner()) = Some(HeadsetLog {
            logcat: BufWriter::new(File::create(dir.join("headset").join("logcat.txt"))?),
            properties: BufWriter::new(File::create(dir.join("headset").join("getprop.txt"))?),
            next_seq: None,
            lost: 0,
        });
        HEADSET_ACTIVE.store(true, Ordering::Relaxed);

        let notes = Arc::new(Mutex::new(Vec::new()));

        // Where every log file stands now.
        let log_dirs = platform::log_dirs();
        let mut tails = HashMap::new();
        for (d, _) in &log_dirs {
            for f in files_in(d) {
                if let Ok(m) = fs::metadata(&f) {
                    tails.insert(f, m.len());
                }
            }
        }

        // The whole headset's logcat, with adb, from each headset on USB debugging.
        let mut adb_logcat = Vec::new();
        if let Some(adb) = crate::usb::Adb::find() {
            match adb.ready_devices() {
                Ok(devices) => {
                    for serial in devices {
                        let path = dir.join("headset").join(format!("adb-logcat-{}.txt", sanitize(&serial)));
                        let spawned = File::create(&path).and_then(|out| {
                            adb.command()
                                .args(["-s", &serial, "logcat", "-b", "all", "-v", "threadtime", "-v", "year"])
                                .stdin(Stdio::null())
                                .stdout(out.try_clone()?)
                                .stderr(out)
                                .spawn()
                        });
                        match spawned {
                            Ok(c) => adb_logcat.push(c),
                            Err(e) => notes.lock().unwrap().push(format!("adb logcat on {serial}: {e}")),
                        }
                    }
                }
                Err(e) => notes.lock().unwrap().push(format!("adb devices: {e}")),
            }
        }

        // Status once a second, and crash dumps as they appear.
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = {
            let stop = stop.clone();
            let status = status.clone();
            let dir = dir.clone();
            let notes = notes.clone();
            std::thread::Builder::new()
                .name("logcapture".into())
                .spawn(move || sample(&dir, &status, started, &stop, &notes))?
        };

        Ok(Self {
            dir,
            started,
            started_local,
            started_instant: Instant::now(),
            tails,
            log_dirs,
            sampler: Some((stop, sampler)),
            adb_logcat,
            notes,
        })
    }

    /// Stops everything that records continuously. Idempotent.
    fn stop_recording(&mut self) {
        crate::logbuf::stop_capture();
        HEADSET_ACTIVE.store(false, Ordering::Relaxed);
        if let Some(mut h) = HEADSET.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if h.next_seq.is_none() {
                let _ = writeln!(
                    h.logcat,
                    "[OpenLink: nothing came from the headset. Was it connected, with an OpenLink app \
                     that sends its log (protocol {} or later)?]",
                    openlink_protocol::PROTOCOL_VERSION
                );
            } else if h.lost > 0 {
                let _ = writeln!(h.logcat, "[OpenLink: {} pieces lost on the network in all]", h.lost);
            }
            let _ = h.logcat.flush();
            let _ = h.properties.flush();
        }
        if let Some((stop, thread)) = self.sampler.take() {
            stop.store(true, Ordering::Relaxed);
            let _ = thread.join();
        }
        for mut c in self.adb_logcat.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Stops gathering, adds everything that is collected at the end and zips it.
    fn finish(mut self, settings: &Mutex<Settings>, progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
        // The headset gets a moment to send its last lines: it is told to stop only below.
        std::thread::sleep(Duration::from_millis(300));
        self.stop_recording();
        let stopped_local = crate::logbuf::local_date_time();
        let duration = self.started_instant.elapsed();

        progress("copying Steam and SteamVR logs");
        for (d, name) in self.log_dirs.clone() {
            self.copy_logs(&d, &self.dir.join(name));
        }

        progress("copying settings");
        self.copy_settings(settings);

        progress("asking the system (this can take a minute)");
        let commands = platform::commands(self.started, &self.dir.join("system"));
        let system = self.dir.join("system");
        let _ = fs::create_dir_all(&system);
        let failures = run_all(&system, commands);
        self.notes.lock().unwrap().extend(failures);
        platform::extra(&self.dir, self.started, &mut self.notes.lock().unwrap());
        self.write_environment();

        if let Some(adb) = crate::usb::Adb::find() {
            progress("asking the headset over adb");
            if let Ok(devices) = adb.ready_devices() {
                for serial in devices {
                    self.adb_snapshot(&adb, &serial);
                }
            }
        }

        self.write_readme(&stopped_local, duration);

        progress("zipping");
        let out_dir = dirs::download_dir()
            .filter(|d| d.is_dir())
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let name = self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let zip_path = out_dir.join(format!("openlink-{name}.zip"));
        zip_dir(&self.dir, &zip_path, &format!("openlink-{name}")).map_err(|e| format!("cannot write {}: {e}", zip_path.display()))?;
        if let Err(e) = fs::remove_dir_all(&self.dir) {
            log::warn!("cannot remove {}: {e}", self.dir.display());
        }
        Ok(zip_path)
    }

    /// Log files of `from` written while gathering: SteamVR's whole (they start over with each
    /// run of SteamVR, and how it started matters), the others from where they stood.
    fn copy_logs(&self, from: &Path, to: &Path) {
        let since = self.started - MTIME_SLACK;
        for path in files_in(from) {
            let Ok(meta) = fs::metadata(&path) else { continue };
            if meta.modified().is_ok_and(|m| m < since) && !always_whole(&path) {
                continue;
            }
            let Some(name) = path.file_name() else { continue };
            let whole = always_whole(&path) || steamvr_log(&path);
            let offset = match self.tails.get(&path) {
                Some(&len) if !whole && len <= meta.len() => len,
                _ => 0,
            };
            if offset == meta.len() && meta.len() > 0 && !whole {
                continue;
            }
            let _ = fs::create_dir_all(to);
            if let Err(e) = copy_from(&path, &to.join(name), offset, meta.len()) {
                self.notes.lock().unwrap().push(format!("{}: {e}", path.display()));
            }
        }
    }

    fn copy_settings(&self, settings: &Mutex<Settings>) {
        let out = self.dir.join("settings");
        let _ = fs::create_dir_all(&out);
        // OpenLink's, without the hotspot's password.
        let mut value = serde_json::to_value(&*settings.lock().unwrap()).unwrap_or_default();
        if let Some(p) = value.get_mut("hotspot_password") {
            *p = "(removed)".into();
        }
        let _ = fs::write(out.join("openlink-settings.json"), serde_json::to_string_pretty(&value).unwrap_or_default());

        for (path, name) in platform::settings_files() {
            if path.is_file() {
                let _ = fs::copy(&path, out.join(name));
            } else if path.is_dir() {
                copy_tree(&path, &out.join(name), 2);
            }
        }

        // Which drivers SteamVR loads, from where, and how fresh OpenLink's is.
        if let Some(vrpaths) = openvr_paths() {
            let _ = fs::copy(&vrpaths, out.join("openvrpaths.vrpath"));
            let mut text = String::new();
            let json: serde_json::Value =
                fs::read(&vrpaths).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            for key in ["runtime", "external_drivers"] {
                for d in json.get(key).and_then(|v| v.as_array()).into_iter().flatten() {
                    let Some(d) = d.as_str() else { continue };
                    text.push_str(&format!("==== {key}: {d}\n"));
                    list_tree(Path::new(d), &mut text, 0, if key == "runtime" { 1 } else { 4 });
                }
            }
            // SteamVR's version and branch.
            if let Some(runtime) = json.get("runtime").and_then(|v| v.get(0)).and_then(|v| v.as_str()) {
                let steamapps = Path::new(runtime).parent().and_then(Path::parent);
                if let Some(manifest) = steamapps.map(|s| s.join("appmanifest_250820.acf")).filter(|p| p.is_file()) {
                    let _ = fs::copy(manifest, out.join("steamvr-appmanifest_250820.acf"));
                }
            }
            let _ = fs::write(out.join("steamvr-drivers.txt"), text);
        }
    }

    /// Environment variables that change how graphics, audio or OpenLink behave (not all of
    /// them: some hold tokens).
    fn write_environment(&self) {
        const PREFIXES: &[&str] = &[
            "XDG_", "WAYLAND_", "DISPLAY", "DESKTOP_SESSION", "RUST_LOG", "RUST_BACKTRACE", "VK_", "__GL",
            "__NV", "__VK", "DRI_PRIME", "MESA", "RADV_", "AMD_", "NV_", "OPENLINK", "LANG", "LC_",
            "PROCESSOR_", "NUMBER_OF_PROCESSORS", "OS", "SDL_", "QT_QPA", "GDK_BACKEND", "PIPEWIRE",
            "PULSE", "ADB", "ANDROID", "STEAM_RUNTIME", "PRESSURE_VESSEL", "LD_PRELOAD", "PATH",
        ];
        let mut vars: Vec<(String, String)> = std::env::vars_os()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .filter(|(k, _)| PREFIXES.iter().any(|p| k.to_ascii_uppercase().starts_with(p)))
            .collect();
        vars.sort();
        let text: String = vars.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        let _ = fs::write(self.dir.join("system").join("environment.txt"), text);
    }

    /// The headset's state over adb (developer mode).
    fn adb_snapshot(&self, adb: &crate::usb::Adb, serial: &str) {
        let dir = self.dir.join("headset").join(format!("adb-{}", sanitize(serial)));
        let _ = fs::create_dir_all(&dir);
        let shell = |name: &str, cmd: &str| Cmd {
            file: Some(format!("{name}.txt")),
            program: adb.command().get_program().to_owned(),
            args: ["-s", serial, "shell", cmd].iter().map(|s| s.into()).collect(),
            timeout: Duration::from_secs(30),
        };
        let cmds = vec![
            shell("getprop", "getprop"),
            shell("openlink-package", "dumpsys package org.openlink.quest"),
            shell("openlink-memory", "dumpsys meminfo org.openlink.quest"),
            shell("battery", "dumpsys battery"),
            shell("thermal", "dumpsys thermalservice"),
            shell("wifi", "dumpsys wifi"),
            shell("connectivity", "dumpsys connectivity"),
            shell("audio", "dumpsys audio"),
            shell("media-codecs", "dumpsys media.player"),
            shell("processes", "top -b -n 1"),
            shell("ip-addr", "ip addr"),
            shell("crash-log", "logcat -b crash -d -v threadtime -v year"),
            shell("tombstones", "ls -la /data/tombstones"),
            shell("anr", "ls -la /data/anr"),
        ];
        let failures = run_all(&dir, cmds);
        self.notes.lock().unwrap().extend(failures.into_iter().map(|f| format!("headset {serial}: {f}")));
    }

    fn write_readme(&self, stopped_local: &str, duration: Duration) {
        let mut t = String::new();
        t.push_str("OpenLink logs\n=============\n\n");
        t.push_str(&format!("OpenLink {} (protocol {})\n", env!("CARGO_PKG_VERSION"), openlink_protocol::PROTOCOL_VERSION));
        t.push_str(&format!("Platform: {} {}\n", std::env::consts::OS, std::env::consts::ARCH));
        t.push_str(&format!("Gathered from {} to {} (local time), {} s\n\n", self.started_local, stopped_local, duration.as_secs()));
        t.push_str(
            "openlink/    OpenLink's log (debug level, after the lines kept from before) and its\n\
             \x20            status and statistics once a second\n\
             headset/     the headset app's logcat and properties, sent over the stream; with adb,\n\
             \x20            the whole headset's logcat and state\n\
             steam-logs/  Steam's and SteamVR's logs written meanwhile (vrserver.txt has the\n\
             \x20            OpenLink driver's lines; SteamVR's logs whole, Steam's from the start)\n\
             crash-dumps/ crash dumps that appeared meanwhile\n\
             settings/    OpenLink's (without the hotspot password) and SteamVR's settings, the\n\
             \x20            drivers SteamVR loads\n\
             system/      OS, hardware, drivers, audio, network, processes; system logs meanwhile\n",
        );
        let notes = self.notes.lock().unwrap();
        if !notes.is_empty() {
            t.push_str("\nWhat could not be gathered:\n");
            for n in notes.iter() {
                t.push_str(&format!("  - {n}\n"));
            }
        }
        let _ = fs::write(self.dir.join("README.txt"), t);
    }
}

/// Logs SteamVR starts over with each run: `vrserver.txt`, `vrcompositor.txt`,
/// `vrclient_*.txt`, `driver_*.txt` (and their `.previous` from the run before).
fn steamvr_log(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    name.starts_with("vr") || name.starts_with("driver_") || name.starts_with("steamvr")
}

/// Files copied whole even if nothing wrote to them: Steam's picture of the machine.
fn always_whole(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "steamsysinfo.txt")
}

/// The sampler thread: status once a second, crash dumps as they appear.
fn sample(dir: &Path, status: &Mutex<Status>, started: SystemTime, stop: &AtomicBool, notes: &Mutex<Vec<String>>) {
    let mut out = match File::create(dir.join("openlink").join("status.txt")) {
        Ok(f) => BufWriter::new(f),
        Err(e) => {
            notes.lock().unwrap().push(format!("status.txt: {e}"));
            return;
        }
    };
    let dump_dirs = platform::dump_dirs();
    let mut copied: HashMap<PathBuf, u64> = HashMap::new();
    let mut last_scan: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let _ = out.write_all(status_snapshot(status).as_bytes());
        let _ = out.flush();
        if last_scan.is_none_or(|t| t.elapsed() >= DUMP_SCAN_PERIOD) {
            last_scan = Some(Instant::now());
            for (d, name) in &dump_dirs {
                copy_new_dumps(d, &dir.join("crash-dumps").join(name), started, &mut copied, notes);
            }
        }
        // Sleep in short steps so stopping is quick.
        let until = Instant::now() + SAMPLE_PERIOD;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    for (d, name) in &dump_dirs {
        copy_new_dumps(d, &dir.join("crash-dumps").join(name), started, &mut copied, notes);
    }
}

/// One status entry: what the window and the statistics window show.
fn status_snapshot(status: &Mutex<Status>) -> String {
    let st = status.lock().unwrap().clone();
    let stats = st.stats.lock().unwrap();
    let mut t = format!("==== {}\n", crate::logbuf::local_date_time());
    t.push_str(&format!(
        "driver_connected: {}\nlast_error: {:?}\nsteamvr_gpu: {:?}\nvpns: {:?}\nusb: {:?} {:?}\nhotspot: {:?}\n",
        st.driver_connected, st.last_error, st.steamvr_gpu, st.vpn.running, st.usb, st.usb_link, st.hotspot
    ));
    t.push_str(&format!(
        "audio: speakers {} microphone {} error {:?} microphone format {:?}\n",
        st.audio.speakers, st.audio.microphone, st.audio.error, st.audio.microphone_format
    ));
    t.push_str(&format!("headset: {:?}\n", st.headset));
    t.push_str(&format!("gpu: {:?}\n", stats.gpu));
    t.push_str(&format!("encoder: {:?}\n", stats.encoder()));
    t.push_str(&format!("driver: {:?}\n", stats.driver()));
    t.push_str(&format!("latency: {:?}\n", stats.latency));
    t.push_str(&format!("headset_rates: {:?}\n", stats.headset));
    t
}

fn copy_new_dumps(
    from: &Path,
    to: &Path,
    started: SystemTime,
    copied: &mut HashMap<PathBuf, u64>,
    notes: &Mutex<Vec<String>>,
) {
    for path in files_in(from) {
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.modified().is_ok_and(|m| m < started - MTIME_SLACK) || copied.get(&path) == Some(&meta.len()) {
            continue;
        }
        let Some(name) = path.file_name() else { continue };
        copied.insert(path.clone(), meta.len());
        if meta.len() > MAX_DUMP {
            notes.lock().unwrap().push(format!("{} left out: {} MB", path.display(), meta.len() >> 20));
            continue;
        }
        let _ = fs::create_dir_all(to);
        if let Err(e) = fs::copy(&path, to.join(name)) {
            notes.lock().unwrap().push(format!("{}: {e}", path.display()));
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Running commands
// ------------------------------------------------------------------------------------------------

/// A program whose output goes into the archive.
pub(crate) struct Cmd {
    /// File in the output folder for its stdout and stderr; `None` for one that writes its own
    /// file (dxdiag).
    pub file: Option<String>,
    pub program: std::ffi::OsString,
    pub args: Vec<std::ffi::OsString>,
    pub timeout: Duration,
}

impl Cmd {
    pub fn new(file: &str, program: &str, args: &[&str]) -> Self {
        Self {
            file: Some(format!("{file}.txt")),
            program: program.into(),
            args: args.iter().map(|a| a.into()).collect(),
            timeout: Duration::from_secs(20),
        }
    }

    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
}

/// Runs `cmds` a few at a time, each into its file in `dir`. Returns what failed (commands that
/// are not installed are not failures: not every system has every tool).
fn run_all(dir: &Path, cmds: Vec<Cmd>) -> Vec<String> {
    const PARALLEL: usize = 6;
    let failures = Mutex::new(Vec::new());
    let queue = Mutex::new(cmds.into_iter());
    std::thread::scope(|s| {
        for _ in 0..PARALLEL {
            s.spawn(|| loop {
                let Some(cmd) = queue.lock().unwrap().next() else { return };
                if let Err(e) = run(dir, &cmd) {
                    failures.lock().unwrap().push(e);
                }
            });
        }
    });
    failures.into_inner().unwrap()
}

fn run(dir: &Path, cmd: &Cmd) -> Result<(), String> {
    let line = std::iter::once(cmd.program.to_string_lossy())
        .chain(cmd.args.iter().map(|a| a.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");
    let mut c = Command::new(&cmd.program);
    c.args(&cmd.args).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    let path = cmd.file.as_ref().map(|f| dir.join(f));
    let mut out = match &path {
        Some(p) => {
            let mut f = File::create(p).map_err(|e| format!("{}: {e}", p.display()))?;
            let _ = writeln!(f, "$ {line}");
            let _ = f.flush();
            c.stdout(f.try_clone().map_err(|e| e.to_string())?).stderr(f.try_clone().map_err(|e| e.to_string())?);
            Some(f)
        }
        None => {
            c.stdout(Stdio::null()).stderr(Stdio::null());
            None
        }
    };
    let started = Instant::now();
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(p) = &path {
                let _ = fs::remove_file(p);
            }
            return Ok(());
        }
        Err(e) => return Err(format!("{line}: {e}")),
    };
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if started.elapsed() > cmd.timeout => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(f) = &mut out {
                    let _ = f.seek(io::SeekFrom::End(0));
                    let _ = writeln!(f, "\n[OpenLink: stopped after {} s]", cmd.timeout.as_secs());
                }
                return Err(format!("{line}: did not finish within {} s", cmd.timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("{line}: {e}")),
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Files
// ------------------------------------------------------------------------------------------------

/// The plain files directly in `dir`.
fn files_in(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect()
}

/// Copies `from[offset..len]`, keeping at most the last [`MAX_LOG`] bytes.
fn copy_from(from: &Path, to: &Path, offset: u64, len: u64) -> io::Result<()> {
    let mut src = File::open(from)?;
    let start = offset.max(len.saturating_sub(MAX_LOG));
    src.seek(io::SeekFrom::Start(start))?;
    let mut dst = BufWriter::new(File::create(to)?);
    if start > 0 {
        writeln!(
            dst,
            "[OpenLink: {} bytes before this were written before gathering started{}]",
            start,
            if start > offset { " or cut for size" } else { "" }
        )?;
    }
    // Only what was there when looked at: a log still being written could grow forever.
    io::copy(&mut src.take(len - start), &mut dst)?;
    dst.flush()
}

/// Copies a folder of settings, `depth` levels deep, skipping anything large.
fn copy_tree(from: &Path, to: &Path, depth: u32) {
    let _ = fs::create_dir_all(to);
    for e in fs::read_dir(from).into_iter().flatten().flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() && depth > 0 {
            copy_tree(&e.path(), &to.join(e.file_name()), depth - 1);
        } else if t.is_file() && e.metadata().is_ok_and(|m| m.len() < 16 << 20) {
            let _ = fs::copy(e.path(), to.join(e.file_name()));
        }
    }
}

/// Appends a listing of `dir` (sizes and modification times), `depth` levels deep.
fn list_tree(dir: &Path, out: &mut String, indent: usize, depth: u32) {
    let mut entries: Vec<_> = fs::read_dir(dir).into_iter().flatten().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let Ok(meta) = e.metadata() else { continue };
        let modified = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or_else(String::new, |d| utc_iso(d.as_secs()));
        out.push_str(&format!(
            "{:indent$}{}{} {} {}\n",
            "",
            e.file_name().to_string_lossy(),
            if meta.is_dir() { "/" } else { "" },
            if meta.is_dir() { String::new() } else { format!("{} bytes", meta.len()) },
            modified,
        ));
        if meta.is_dir() && depth > 0 {
            list_tree(&e.path(), out, indent + 2, depth - 1);
        }
    }
}

/// Zips `dir` into `to`, under a top folder `root` so unpacking makes one folder.
fn zip_dir(dir: &Path, to: &Path, root: &str) -> io::Result<()> {
    use zip::write::SimpleFileOptions;
    let tmp = to.with_extension("zip.part");
    let mut zip = zip::ZipWriter::new(BufWriter::new(File::create(&tmp)?));
    let t = crate::logbuf::LocalTime::now();
    let mtime = zip::DateTime::from_date_and_time(t.year, t.month, t.day, t.hour, t.minute, t.second).unwrap_or_default();
    let mut stack = vec![dir.to_path_buf()];
    let mut files = Vec::new();
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d)?.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(e.path());
            } else {
                files.push(e.path());
            }
        }
    }
    files.sort();
    for path in files {
        let rel = path.strip_prefix(dir).unwrap_or(&path);
        let name = std::iter::once(root.to_owned())
            .chain(rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()))
            .collect::<Vec<_>>()
            .join("/");
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(mtime)
            .large_file(len >= u32::MAX as u64);
        zip.start_file(name, options).map_err(io::Error::other)?;
        io::copy(&mut File::open(&path)?, &mut zip)?;
    }
    zip.finish().map_err(io::Error::other)?.flush()?;
    fs::rename(&tmp, to)
}

/// "YYYY-MM-DD_HH-MM-SS", local time, for file names.
fn file_stamp() -> String {
    let t = crate::logbuf::LocalTime::now();
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
}

/// `s` with anything a file name cannot hold replaced (adb serials can be `ip:port`).
fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

/// "YYYY-MM-DDTHH:MM:SSZ" for seconds since the Unix epoch (UTC; for listings, and for
/// Windows' event log queries, which want UTC).
fn utc_iso(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Seconds since the Unix epoch.
fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Steam's folders on this PC, the main one first.
pub fn steam_roots() -> Vec<PathBuf> {
    platform::steam_roots()
}

/// `openvrpaths.vrpath`, where SteamVR notes its folders and the external drivers. OpenVR lets
/// `VR_PATHREG_OVERRIDE` name another file, and so do we: it makes installing testable without
/// touching the real one.
pub fn openvr_paths() -> Option<PathBuf> {
    match std::env::var_os("VR_PATHREG_OVERRIDE") {
        Some(p) => Some(PathBuf::from(p)).filter(|p| p.is_file()),
        None => platform::openvr_paths(),
    }
}

/// Opens the folder holding `path` in the file manager, with `path` selected where it can.
pub fn show_in_folder(path: &Path) {
    // Off the window's thread: asking the file manager can take a moment.
    let path = path.to_owned();
    let _ = std::thread::Builder::new().name("show-in-folder".into()).spawn(move || platform::show_in_folder(&path));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_iso_matches_known_dates() {
        assert_eq!(utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_iso(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_iso(1_796_000_000), "2026-11-30T00:53:20Z");
    }

    #[test]
    fn steamvr_logs_are_told_from_steams() {
        assert!(steamvr_log(Path::new("/x/logs/vrserver.txt")));
        assert!(steamvr_log(Path::new("/x/logs/vrclient_steam.previous.txt")));
        assert!(steamvr_log(Path::new("/x/logs/driver_vrlink.txt")));
        assert!(!steamvr_log(Path::new("/x/logs/content_log.txt")));
    }

    #[test]
    fn copy_from_takes_only_the_new_part() {
        let dir = std::env::temp_dir().join(format!("openlink-copy-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("a.txt");
        fs::write(&src, "old\nnew\n").unwrap();
        copy_from(&src, &dir.join("b.txt"), 4, 8).unwrap();
        let out = fs::read_to_string(dir.join("b.txt")).unwrap();
        assert!(out.ends_with("]\nnew\n"), "{out:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn headset_log_notes_lost_pieces() {
        let dir = std::env::temp_dir().join(format!("openlink-headset-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        *HEADSET.lock().unwrap() = Some(HeadsetLog {
            logcat: BufWriter::new(File::create(dir.join("l")).unwrap()),
            properties: BufWriter::new(File::create(dir.join("p")).unwrap()),
            next_seq: None,
            lost: 0,
        });
        headset_log(LogStream::Logcat, 0, "a\n");
        headset_log(LogStream::Logcat, 3, "b\n");
        let mut h = HEADSET.lock().unwrap().take().unwrap();
        h.logcat.flush().unwrap();
        assert_eq!(h.lost, 2);
        let text = fs::read_to_string(dir.join("l")).unwrap();
        assert!(text.starts_with("a\n[OpenLink: 2 pieces") && text.ends_with("b\n"), "{text:?}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
