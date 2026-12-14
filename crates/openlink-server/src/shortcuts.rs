//! The PC's launchable shortcuts, offered to the headset's game launcher.
//!
//! Only the user's own `.desktop` entries are listed (`~/Desktop` and
//! `~/.local/share/applications`), smallest first: those are the shortcuts a person actually
//! put there, not every system application. Launching goes through `gio launch`, so the
//! desktop file's own `Exec`, environment and working directory are used exactly as the
//! desktop would.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One launchable desktop entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Stable for as long as the set of entries does not change.
    pub id: u32,
    pub name: String,
    pub file: PathBuf,
}

/// The directories searched, in order: the desktop and the user's application menu.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(desktop) = dirs::desktop_dir() {
        dirs.push(desktop);
    } else if let Some(home) = dirs::home_dir() {
        dirs.push(home.join("Desktop"));
    }
    if let Some(data) = dirs::data_dir() {
        dirs.push(data.join("applications"));
    }
    dirs
}

/// Every launchable shortcut in [`search_dirs`], sorted by name.
pub fn scan() -> Vec<Entry> {
    scan_dirs(&search_dirs())
}

/// Every launchable shortcut in `dirs`, sorted case-insensitively by name and with duplicate
/// names kept once (the first directory wins).
pub fn scan_dirs(dirs: &[PathBuf]) -> Vec<Entry> {
    let mut found = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            if let Some(name) = desktop_name(&path) {
                found.push((name, path));
            }
        }
    }
    found.sort_by(|a, b| {
        a.0.to_lowercase()
            .cmp(&b.0.to_lowercase())
            .then_with(|| a.1.cmp(&b.1))
    });
    found.dedup_by(|a, b| a.0 == b.0);
    found
        .into_iter()
        .enumerate()
        .map(|(id, (name, file))| Entry {
            id: id as u32,
            name,
            file,
        })
        .collect()
}

/// The `Name` of a visible `[Desktop Entry]` of type Application, with a non-empty `Exec`.
fn desktop_name(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut kind = None;
    let mut name = None;
    let mut exec = None;
    let mut hidden = false;
    let mut no_display = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Type" => kind = Some(value.to_owned()),
            "Name" => name = Some(value.to_owned()),
            "Exec" => exec = Some(value.to_owned()),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if hidden || no_display || kind.as_deref() != Some("Application") {
        return None;
    }
    if exec.is_none_or(|e| e.is_empty()) {
        return None;
    }
    name.filter(|n| !n.is_empty())
}

/// Launch the shortcut with this id, as the desktop would.
pub fn launch(id: u32) -> io::Result<()> {
    let entry = scan().into_iter().find(|e| e.id == id).ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("no shortcut with id {id}"))
    })?;
    log::info!(
        "launching shortcut {} ({})",
        entry.name,
        entry.file.display()
    );
    for (program, args) in [
        ("gio", vec!["launch".as_ref(), entry.file.as_os_str()]),
        ("kioclient5", vec!["exec".as_ref(), entry.file.as_os_str()]),
        ("kioclient", vec!["exec".as_ref(), entry.file.as_os_str()]),
    ] {
        match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no desktop launcher found (gio, kioclient5 or kioclient)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openlink-shortcuts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(dir: &Path, file: &str, text: &str) -> PathBuf {
        let path = dir.join(file);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn reads_a_visible_application() {
        let dir = temp_dir();
        let path = entry(
            &dir,
            "game.desktop",
            "[Desktop Entry]\nType=Application\nName=Beat Saber 1.39.1 \nExec=/bin/true\n",
        );
        assert_eq!(desktop_name(&path).as_deref(), Some("Beat Saber 1.39.1"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_hidden_links_and_entries_without_exec() {
        let dir = temp_dir();
        for (file, text) in [
            (
                "hidden.desktop",
                "[Desktop Entry]\nType=Application\nName=Hidden\nExec=/bin/true\nHidden=true\n",
            ),
            (
                "nodisplay.desktop",
                "[Desktop Entry]\nType=Application\nName=Dock\nExec=/bin/true\nNoDisplay=true\n",
            ),
            (
                "link.desktop",
                "[Desktop Entry]\nType=Link\nName=Link\nExec=/bin/true\n",
            ),
            (
                "noexec.desktop",
                "[Desktop Entry]\nType=Application\nName=Nothing\n",
            ),
        ] {
            assert_eq!(desktop_name(&entry(&dir, file, text)), None, "{file}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sorts_by_name_and_keeps_one_of_each() {
        let first = temp_dir();
        let second = temp_dir();
        entry(
            &first,
            "b.desktop",
            "[Desktop Entry]\nType=Application\nName=beta\nExec=/bin/true\n",
        );
        entry(
            &first,
            "a.desktop",
            "[Desktop Entry]\nType=Application\nName=Alpha\nExec=/bin/true\n",
        );
        entry(
            &second,
            "a.desktop",
            "[Desktop Entry]\nType=Application\nName=Alpha\nExec=/bin/true\n",
        );
        entry(&second, "c.txt", "not a desktop file");
        let list = scan_dirs(&[first.clone(), second.clone()]);
        assert_eq!(
            list.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["Alpha", "beta"]
        );
        assert_eq!(list.iter().map(|e| e.id).collect::<Vec<_>>(), [0, 1]);
        std::fs::remove_dir_all(first).unwrap();
        std::fs::remove_dir_all(second).unwrap();
    }
}
