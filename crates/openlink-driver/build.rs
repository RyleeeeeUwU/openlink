//! Stamps the driver with a hash of the sources it is built from (`BUILD_MARK` in `lib.rs`), by
//! which the desktop app tells whether SteamVR has the driver that fits it. The library's bytes
//! cannot tell: cargo builds it differently together with other crates than alone, and the
//! version number does not change between beta builds.

use std::path::{Path, PathBuf};

fn main() {
    let mut files = Vec::new();
    for dir in ["src", "../openlink-protocol/src", "../openlink-tracking/src"] {
        println!("cargo:rerun-if-changed={dir}");
        collect(Path::new(dir), &mut files);
    }
    files.sort();
    // FNV-1a: tells builds apart without a dependency; nothing here needs to resist an attacker.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for f in files {
        let name = f.to_string_lossy().replace('\\', "/");
        let text = std::fs::read(&f).unwrap_or_else(|e| panic!("cannot read {name}: {e}"));
        // Without carriage returns: git may check the same sources out with or without them.
        for b in name.bytes().chain(text.into_iter().filter(|&b| b != b'\r')) {
            hash = (hash ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    println!("cargo:rustc-env=OPENLINK_DRIVER_BUILD={hash:016x}");
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else {
            out.push(p);
        }
    }
}
