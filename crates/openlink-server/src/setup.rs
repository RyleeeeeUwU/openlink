//! Whether everything OpenLink needs on the PC is installed (SteamVR, the OpenLink driver in it,
//! the headset's audio devices) and Windows Firewall lets the headset in, and putting right what can
//! be from here.
//!
//! The window shows the result ([`Setup::snapshot`]); the checks read files, list devices and
//! processes, so they run on a thread of their own, now and then.
//!
//! SteamVR loads external drivers from the folders listed in `openvrpaths.vrpath`, which its
//! `vrpathreg` tool edits. The driver that fits this app is the one that came with it (the two
//! must speak the same protocol version), so "latest" here means that one: [`find_bundle`].
//! Several registered copies (an older archive's folder, a source build) are a trap: SteamVR
//! loads one of them, and not necessarily the right one. Installing therefore unregisters every
//! other copy. It leaves their files alone, as they may be someone's build or archive.

use crate::config::{ConnectionMode, Settings};
use crate::firewall::Firewall;
use crate::logcapture;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(windows)]
const PLATFORM_DIR: &str = "win64";
#[cfg(not(windows))]
const PLATFORM_DIR: &str = "linux64";
/// The driver library's name in a driver folder.
#[cfg(windows)]
const LIBRARY: &str = "driver_openlink.dll";
#[cfg(not(windows))]
const LIBRARY: &str = "driver_openlink.so";
/// The driver library's name as cargo builds it.
#[cfg(windows)]
const BUILT_LIBRARY: &str = "driver_openlink.dll";
#[cfg(not(windows))]
const BUILT_LIBRARY: &str = "libdriver_openlink.so";
#[cfg(windows)]
const VRPATHREG: &str = "bin/win64/vrpathreg.exe";
#[cfg(not(windows))]
const VRPATHREG: &str = "bin/vrpathreg.sh";
const MANIFEST: &str = "driver.vrdrivermanifest";
const DRIVER_NAME: &str = "openlink";

/// Things can be installed or removed behind our back (Steam, Device Manager): look again this
/// often while something is missing, as the user is probably fixing it...
const RECHECK_PROBLEM: Duration = Duration::from_secs(3);
/// ...and this often once all is well.
const RECHECK_OK: Duration = Duration::from_secs(20);

/// The OpenLink driver, as SteamVR sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Driver {
    /// Registered once, and the one this app came with (or there is nothing to compare with).
    Ready(PathBuf),
    /// No OpenLink driver is registered.
    Missing,
    /// Registered, but its files are gone (the folder was moved or deleted).
    Broken(PathBuf),
    /// Registered, but not the one this app came with.
    Outdated(PathBuf),
    /// Several copies are registered.
    Duplicates(Vec<PathBuf>),
    /// Registered and up to date, but switched off in SteamVR, which does that itself after a
    /// crash ("safe mode").
    Blocked(PathBuf),
}

/// The headset's audio devices.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Audio {
    Ready,
    /// Windows: these of Steam's virtual devices are not installed, or disabled.
    Missing(Vec<&'static str>),
    /// Windows: these are installed more than once, and only one copy of each carries sound.
    Duplicated(Vec<&'static str>),
    /// They are there but do not work, or cannot be checked.
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Checks {
    /// Steam's folder was found (always true when SteamVR was).
    pub steam: bool,
    pub steamvr: Option<PathBuf>,
    /// vrserver runs: it keeps the driver's library open, so nothing can be installed.
    pub steamvr_running: bool,
    pub driver: Driver,
    /// Why this app has no driver to install, when it has none.
    pub no_bundle: Option<String>,
    pub audio: Audio,
    pub firewall: Firewall,
}

impl Checks {
    /// What streaming cannot do without.
    pub fn can_stream(&self) -> bool {
        self.steamvr.is_some() && matches!(self.driver, Driver::Ready(_))
    }

    pub fn all_ok(&self) -> bool {
        self.can_stream() && self.audio == Audio::Ready && self.firewall == Firewall::Open
    }
}

/// What an installation reported.
pub type Outcome = Result<String, String>;

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// `None` until the first check is done.
    pub checks: Option<Checks>,
    pub installing_driver: bool,
    pub installing_audio: bool,
    pub allowing_firewall: bool,
    pub driver_outcome: Option<Outcome>,
    pub audio_outcome: Option<Outcome>,
    pub firewall_outcome: Option<Outcome>,
}

#[derive(Default)]
struct State {
    shown: Snapshot,
    checking: bool,
    checked: Option<Instant>,
}

#[derive(Clone)]
pub struct Setup(Arc<Mutex<State>>, Arc<Mutex<Settings>>);

impl Setup {
    pub fn new(settings: Arc<Mutex<Settings>>) -> Self {
        Self(Arc::default(), settings)
    }

    /// The latest result; starts a new check when it is due.
    pub fn snapshot(&self) -> Snapshot {
        let (shown, due) = {
            let st = self.0.lock().unwrap();
            let every = match &st.shown.checks {
                Some(c) if c.all_ok() => RECHECK_OK,
                _ => RECHECK_PROBLEM,
            };
            (st.shown.clone(), st.checked.is_none_or(|t| t.elapsed() > every))
        };
        if due {
            self.check();
        }
        shown
    }

    /// Checks now, in the background.
    pub fn check(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.checking || st.shown.installing_driver || st.shown.installing_audio || st.shown.allowing_firewall {
                return;
            }
            st.checking = true;
        }
        let state = self.0.clone();
        let cable = self.1.lock().unwrap().connection == ConnectionMode::Usb;
        std::thread::spawn(move || {
            let checks = check_all(cable);
            let mut st = state.lock().unwrap();
            if st.shown.checks.as_ref().map_or(Firewall::Open, |c| c.firewall) != checks.firewall {
                log::info!("firewall: {:?} for a headset {}", checks.firewall, if cable { "on the USB cable" } else { "on Wi-Fi" });
            }
            st.shown.checks = Some(checks);
            st.checked = Some(Instant::now());
            st.checking = false;
        });
    }

    /// Registers this app's driver with SteamVR and unregisters every other copy.
    pub fn install_driver(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.shown.installing_driver {
                return;
            }
            st.shown.installing_driver = true;
            st.shown.driver_outcome = None;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let outcome = install_driver();
            match &outcome {
                Ok(t) => log::info!("driver: {t}"),
                Err(e) => log::error!("driver: {e}"),
            }
            {
                let mut st = this.0.lock().unwrap();
                st.shown.driver_outcome = Some(outcome);
                st.shown.installing_driver = false;
            }
            this.check();
        });
    }

    /// Windows: installs Steam's virtual audio devices (asks for administrator rights).
    #[cfg(windows)]
    pub fn install_audio(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.shown.installing_audio {
                return;
            }
            st.shown.installing_audio = true;
            st.shown.audio_outcome = None;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let outcome = crate::elevate::run(crate::audio::install::INSTALL_FLAG);
            // The helper is another process, whose own log lines are not in our log file.
            match &outcome {
                Ok(t) => log::info!("audio devices: {t}"),
                Err(e) => log::error!("the audio devices were not set up: {e}"),
            }
            {
                let mut st = this.0.lock().unwrap();
                st.shown.audio_outcome = Some(outcome);
                st.shown.installing_audio = false;
            }
            this.check();
        });
    }

    /// Windows: lets the headset through Windows Firewall (asks for administrator rights).
    #[cfg(windows)]
    pub fn allow_firewall(&self) {
        {
            let mut st = self.0.lock().unwrap();
            if st.shown.allowing_firewall {
                return;
            }
            st.shown.allowing_firewall = true;
            st.shown.firewall_outcome = None;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let outcome = crate::elevate::run(crate::firewall::ALLOW_FLAG);
            match &outcome {
                Ok(t) => log::info!("firewall: {t}"),
                Err(e) => log::error!("firewall: {e}"),
            }
            {
                let mut st = this.0.lock().unwrap();
                st.shown.firewall_outcome = Some(outcome);
                st.shown.allowing_firewall = false;
            }
            this.check();
        });
    }
}

fn check_all(#[cfg_attr(not(windows), allow(unused_variables))] cable: bool) -> Checks {
    let registry = Registry::load();
    let steamvr = find_steamvr(&registry);
    let bundle = find_bundle();
    let mut driver = driver_state(&registry.openlink_drivers(), bundle.as_ref().ok());
    if let Driver::Ready(p) = &driver {
        if registry.driver_blocked() {
            driver = Driver::Blocked(p.clone());
        }
    }
    Checks {
        steam: steamvr.is_some() || !logcapture::steam_roots().is_empty(),
        steamvr,
        steamvr_running: steamvr_running(),
        driver,
        no_bundle: bundle.err(),
        audio: check_audio(),
        #[cfg(windows)]
        firewall: crate::firewall::check(cable),
        #[cfg(not(windows))]
        firewall: Firewall::Open,
    }
}

#[cfg(windows)]
fn check_audio() -> Audio {
    match crate::audio::check_devices() {
        Ok(missing) if !missing.is_empty() => Audio::Missing(missing),
        Ok(_) => match crate::audio::install::duplicated() {
            Ok(twice) if twice.is_empty() => Audio::Ready,
            Ok(twice) => Audio::Duplicated(twice),
            Err(e) => Audio::Failed(e),
        },
        Err(e) => Audio::Failed(e),
    }
}

/// Elsewhere the app makes its own devices while a headset is connected: nothing to install.
#[cfg(not(windows))]
fn check_audio() -> Audio {
    Audio::Ready
}

// ------------------------------------------------------------------------------------------------
// SteamVR
// ------------------------------------------------------------------------------------------------

/// What `openvrpaths.vrpath` says. Empty when SteamVR was never run.
#[derive(Debug, Default)]
struct Registry(serde_json::Value);

impl Registry {
    fn load() -> Self {
        Self(
            logcapture::openvr_paths()
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default(),
        )
    }

    fn paths(&self, key: &str) -> Vec<PathBuf> {
        self.0[key].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(PathBuf::from).collect()
    }

    /// The registered folders holding an OpenLink driver, or that held one: a folder that is
    /// gone can only be told by its name.
    fn openlink_drivers(&self) -> Vec<PathBuf> {
        self.paths("external_drivers")
            .into_iter()
            .filter(|p| match std::fs::read(p.join(MANIFEST)) {
                Ok(b) => serde_json::from_slice::<serde_json::Value>(&b).is_ok_and(|m| m["name"] == DRIVER_NAME),
                Err(_) => p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(DRIVER_NAME)),
            })
            .collect()
    }

    /// Whether SteamVR's settings keep the driver from loading: SteamVR blocks the external
    /// drivers after a crash until they are allowed again.
    fn driver_blocked(&self) -> bool {
        self.paths("config").iter().any(|dir| {
            std::fs::read(dir.join("steamvr.vrsettings"))
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|s| settings_block_driver(&s))
        })
    }
}

fn settings_block_driver(settings: &serde_json::Value) -> bool {
    let d = &settings["driver_openlink"];
    d["blocked_by_safe_mode"] == true || d["enable"] == false
}

/// SteamVR's folder: `STEAMVR_PATH`, else where SteamVR registered itself, else any Steam
/// library. Only one whose `vrpathreg` exists counts: the registration outlives an uninstall.
fn find_steamvr(registry: &Registry) -> Option<PathBuf> {
    let usable = |p: &PathBuf| p.join(VRPATHREG).is_file();
    std::env::var_os("STEAMVR_PATH")
        .map(PathBuf::from)
        .into_iter()
        .chain(registry.paths("runtime"))
        .find(usable)
        .or_else(|| {
            logcapture::steam_roots()
                .into_iter()
                .flat_map(|root| {
                    let vdf = std::fs::read_to_string(root.join("steamapps").join("libraryfolders.vdf"));
                    std::iter::once(root).chain(library_folders(&vdf.unwrap_or_default()))
                })
                .map(|lib| lib.join("steamapps").join("common").join("SteamVR"))
                .find(usable)
        })
}

/// The `"path"` entries of Steam's `libraryfolders.vdf`.
fn library_folders(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|l| l.trim().strip_prefix("\"path\"")?.trim().strip_prefix('"')?.strip_suffix('"'))
        .map(|p| PathBuf::from(p.replace("\\\\", "\\")))
        .collect()
}

#[cfg(windows)]
fn steamvr_running() -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    // SAFETY: a snapshot we own and close; the entry's size is set as the API requires.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = false;
        let mut more = Process32FirstW(snapshot, &mut e).is_ok();
        while more && !found {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            found = String::from_utf16_lossy(&e.szExeFile[..len]).eq_ignore_ascii_case("vrserver.exe");
            more = Process32NextW(snapshot, &mut e).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

#[cfg(not(windows))]
fn steamvr_running() -> bool {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "vrserver"))
}

// ------------------------------------------------------------------------------------------------
// The driver
// ------------------------------------------------------------------------------------------------

/// The driver this app came with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Bundle {
    /// The driver library.
    library: PathBuf,
    /// The folder with the manifest and resources.
    files: PathBuf,
    /// The folder SteamVR is to load: `files` itself in an archive, `dist/openlink` in a source
    /// tree (as `scripts/install-driver` does), where the two have to be put together first.
    dest: PathBuf,
}

fn find_bundle() -> Result<Bundle, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this app's folder: {e}"))?;
    let dir = exe.parent().unwrap_or(Path::new("."));
    bundle_near(dir).ok_or_else(|| {
        format!(
            "The driver's files are not next to this app ({}). Unpack the whole OpenLink archive and \
             start the app from there. In a source tree, build the driver first: \
             `cargo build --release -p openlink-driver`",
            dir.display()
        )
    })
}

fn bundle_near(dir: &Path) -> Option<Bundle> {
    // A beta archive: the assembled driver is next to the app.
    let packed = dir.join("driver").join(DRIVER_NAME);
    let library = packed.join("bin").join(PLATFORM_DIR).join(LIBRARY);
    if library.is_file() && packed.join(MANIFEST).is_file() {
        return Some(Bundle { library, files: packed.clone(), dest: packed });
    }
    // A source tree: the app runs from target/<profile>. The release driver is preferred, as the
    // install scripts install that one; a debug build beside it is not an update.
    let root = dir.ancestors().find(|d| d.join("driver").join(DRIVER_NAME).join(MANIFEST).is_file())?;
    let library = [root.join("target").join("release"), dir.to_owned()]
        .into_iter()
        .map(|d| d.join(BUILT_LIBRARY))
        .find(|p| p.is_file())?;
    Some(Bundle {
        library,
        files: root.join("driver").join(DRIVER_NAME),
        dest: root.join("dist").join(DRIVER_NAME),
    })
}

fn driver_state(registered: &[PathBuf], bundle: Option<&Bundle>) -> Driver {
    let dir = match registered {
        [] => return Driver::Missing,
        [one] => one.clone(),
        many => return Driver::Duplicates(many.to_vec()),
    };
    let library = dir.join("bin").join(PLATFORM_DIR).join(LIBRARY);
    if !library.is_file() || !dir.join(MANIFEST).is_file() {
        return Driver::Broken(dir);
    }
    match bundle {
        Some(b) if !same_path(&library, &b.library) && !same_build(&library, &b.library) => Driver::Outdated(dir),
        _ => Driver::Ready(dir),
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Whether two driver libraries are built from the same sources, by the mark the driver's `build.rs`
/// puts in them. The version number does not change between beta builds, the files' dates depend on
/// how the archive was unpacked, and cargo does not build the same bytes every time.
fn same_build(a: &Path, b: &Path) -> bool {
    let (Ok(a), Ok(b)) = (std::fs::read(a), std::fs::read(b)) else { return false };
    match (build_mark(&a), build_mark(&b)) {
        (Some(a), Some(b)) => a == b,
        // Drivers from before the mark.
        _ => a == b,
    }
}

fn build_mark(library: &[u8]) -> Option<&[u8]> {
    const MARK: &[u8] = b"openlink-driver-build:";
    let start = library.windows(MARK.len()).position(|w| w == MARK)? + MARK.len();
    let len = library[start..].iter().take(64).position(|&b| b == b';')?;
    Some(&library[start..start + len])
}

/// Puts this app's driver in place, registers it and unregisters the other copies.
fn install_driver() -> Outcome {
    let steamvr = find_steamvr(&Registry::load()).ok_or("SteamVR is not installed. Install it from Steam first.")?;
    if steamvr_running() {
        return Err("SteamVR is running and keeps the old driver open. Close it, then try again.".into());
    }
    let bundle = find_bundle()?;
    assemble(&bundle).map_err(|e| format!("cannot write the driver to {}: {e}", bundle.dest.display()))?;

    let others: Vec<PathBuf> =
        Registry::load().openlink_drivers().into_iter().filter(|p| !same_path(p, &bundle.dest)).collect();
    for old in &others {
        vrpathreg(&steamvr, "removedriver", old)?;
    }
    vrpathreg(&steamvr, "adddriver", &bundle.dest)?;

    // vrpathreg's exit code does not tell whether it worked; the list does.
    let now = Registry::load().openlink_drivers();
    if !now.iter().any(|p| same_path(p, &bundle.dest)) {
        return Err(format!("SteamVR did not register the driver in {}", bundle.dest.display()));
    }
    if let Some(left) = now.iter().find(|p| !same_path(p, &bundle.dest)) {
        return Err(format!("SteamVR still lists an older driver in {}", left.display()));
    }
    Ok(match others.len() {
        0 => "Driver installed.".into(),
        1 => "Driver installed, 1 older copy removed from SteamVR.".into(),
        n => format!("Driver installed, {n} older copies removed from SteamVR."),
    })
}

/// Copies the parts of a source tree's driver into its `dest`. In an archive there is nothing
/// to do.
fn assemble(b: &Bundle) -> std::io::Result<()> {
    if b.files == b.dest {
        return Ok(());
    }
    let bin = b.dest.join("bin").join(PLATFORM_DIR);
    std::fs::create_dir_all(&bin)?;
    // The library first: if it cannot be replaced, nothing else has changed.
    std::fs::copy(&b.library, bin.join(LIBRARY))?;
    copy_dir(&b.files, &b.dest)
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

fn vrpathreg(steamvr: &Path, command: &str, driver: &Path) -> Result<(), String> {
    let mut cmd = Command::new(steamvr.join(VRPATHREG));
    cmd.arg(command).arg(driver);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().map_err(|e| format!("cannot run SteamVR's vrpathreg: {e}"))?;
    log::info!(
        "vrpathreg {command} {}: {} {}",
        driver.display(),
        out.status,
        String::from_utf8_lossy(&out.stdout).trim()
    );
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// Links
// ------------------------------------------------------------------------------------------------

pub const START_STEAMVR: &str = "steam://run/250820";
pub const INSTALL_STEAMVR: &str = "steam://install/250820";
pub const GET_STEAM: &str = "https://store.steampowered.com/about/";

/// Opens a web page or a `steam://` link with whatever handles it.
pub fn open_link(url: &'static str) {
    // Off the window's thread: starting Steam can take a moment.
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            use windows::core::{w, HSTRING};
            use windows::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
            // SAFETY: the strings outlive the call.
            let r = unsafe { ShellExecuteW(None, w!("open"), &HSTRING::from(url), None, None, SW_SHOWNORMAL) };
            // Success is a value above 32, by the API's contract.
            if r.0 as usize <= 32 {
                log::error!("cannot open {url} (code {})", r.0 as usize);
            }
        }
        #[cfg(not(windows))]
        if let Err(e) = Command::new("xdg-open").arg(url).status() {
            log::error!("cannot open {url}: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own for one test, removed afterwards.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("openlink-setup-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        /// A driver folder named `at` whose manifest says `name` and whose library holds `lib`.
        fn driver(&self, at: &str, name: &str, lib: &str) -> PathBuf {
            let d = self.0.join(at);
            let bin = d.join("bin").join(PLATFORM_DIR);
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(d.join(MANIFEST), format!("{{\"name\": \"{name}\"}}")).unwrap();
            std::fs::write(bin.join(LIBRARY), lib).unwrap();
            d
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn finds_only_openlink_drivers() {
        let t = Temp::new("registry");
        let ours = t.driver("a", "openlink", "x");
        let other = t.driver("b", "lighthouse", "x");
        // Someone else's driver in a folder that happens to have our name.
        let misnamed = t.driver("c/openlink", "lighthouse", "x");
        let gone = t.0.join("deleted").join("openlink");
        let r = Registry(serde_json::json!({ "external_drivers": [ours, other, misnamed, gone] }));
        assert_eq!(r.openlink_drivers(), [ours, gone]);
        assert!(Registry::default().openlink_drivers().is_empty());
        assert!(Registry(serde_json::json!({ "external_drivers": null })).openlink_drivers().is_empty());
    }

    #[test]
    fn tells_the_driver_states_apart() {
        let t = Temp::new("states");
        t.driver("app/driver/openlink", "openlink", "new");
        let bundle = bundle_near(&t.0.join("app")).unwrap();
        assert_eq!(bundle.files, bundle.dest);
        let old = t.driver("old/openlink", "openlink", "old");
        let copy = t.driver("copy/openlink", "openlink", "new");
        let gone = t.0.join("gone").join("openlink");
        let state = |r: &[&PathBuf]| driver_state(&r.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>(), Some(&bundle));
        assert_eq!(state(&[]), Driver::Missing);
        assert_eq!(state(&[&bundle.dest]), Driver::Ready(bundle.dest.clone()));
        assert_eq!(state(&[&copy]), Driver::Ready(copy.clone()));
        assert_eq!(state(&[&old]), Driver::Outdated(old.clone()));
        assert_eq!(state(&[&gone]), Driver::Broken(gone.clone()));
        assert_eq!(state(&[&old, &bundle.dest]), Driver::Duplicates(vec![old.clone(), bundle.dest.clone()]));
        // Nothing to compare with: it works as far as we can tell.
        assert_eq!(driver_state(&[old.clone()], None), Driver::Ready(old));
    }

    #[test]
    fn rebuilt_from_the_same_sources_is_the_same_driver() {
        let t = Temp::new("mark");
        let write = |name: &str, content: &str| {
            let p = t.0.join(name);
            std::fs::write(&p, content).unwrap();
            p
        };
        let a = write("a", "x openlink-driver-build:01; y");
        let rebuilt = write("b", "other bytes openlink-driver-build:01;");
        let newer = write("c", "x openlink-driver-build:02; y");
        let unmarked = write("d", "x");
        assert!(same_build(&a, &rebuilt));
        assert!(!same_build(&a, &newer));
        assert!(!same_build(&a, &unmarked));
        assert!(same_build(&unmarked, &unmarked));
        assert!(!same_build(&a, &t.0.join("missing")));
    }

    #[test]
    fn assembles_a_source_trees_driver() {
        let t = Temp::new("source");
        let files = t.0.join("driver").join("openlink");
        std::fs::create_dir_all(files.join("resources")).unwrap();
        std::fs::write(files.join(MANIFEST), "{\"name\": \"openlink\"}").unwrap();
        std::fs::write(files.join("resources").join("x"), "x").unwrap();
        let debug = t.0.join("target").join("debug");
        let release = t.0.join("target").join("release");
        std::fs::create_dir_all(&debug).unwrap();
        std::fs::create_dir_all(&release).unwrap();
        assert_eq!(bundle_near(&debug), None);
        std::fs::write(debug.join(BUILT_LIBRARY), "debug").unwrap();
        assert_eq!(bundle_near(&debug).unwrap().library, debug.join(BUILT_LIBRARY));
        std::fs::write(release.join(BUILT_LIBRARY), "release").unwrap();
        let b = bundle_near(&debug).unwrap();
        assert_eq!(b.library, release.join(BUILT_LIBRARY));
        assemble(&b).unwrap();
        assert_eq!(b.dest, t.0.join("dist").join("openlink"));
        assert!(b.dest.join("resources").join("x").is_file());
        assert_eq!(driver_state(&[b.dest.clone()], Some(&b)), Driver::Ready(b.dest));
    }

    #[test]
    fn reads_steam_library_folders() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\Games\\\\Steam\"\n\t\t\"label\"\t\t\"\"\n\t}\n}\n";
        assert_eq!(library_folders(vdf), [PathBuf::from("D:\\Games\\Steam")]);
    }

    #[test]
    fn sees_a_blocked_driver() {
        let blocked = |s: &str| settings_block_driver(&serde_json::from_str(s).unwrap());
        assert!(blocked(r#"{"driver_openlink": {"blocked_by_safe_mode": true}}"#));
        assert!(blocked(r#"{"driver_openlink": {"enable": false}}"#));
        assert!(!blocked(r#"{"driver_openlink": {"enable": true}}"#));
        assert!(!blocked("{}"));
    }
}
