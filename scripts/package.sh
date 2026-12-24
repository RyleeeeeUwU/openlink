#!/usr/bin/env bash
# Builds the beta archives for testers into dist/release/:
#
#   openlink-<version>-linux-x86_64.zip    desktop app, SteamVR driver, install-driver.sh
#   openlink-<version>-quest.apk           the headset app (Quest 2, Pro, 3, 3S)
#
#   scripts/package.sh
#
# <version> is the crate version and the commit, with "-dirty" if the code has uncommitted changes.
# The Windows archive is made on Windows: scripts\package.ps1.
# No source code goes into the archives: only what runs, the install scripts and a README.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
[ $# -eq 0 ] || { echo "usage: scripts/package.sh" >&2; exit 2; }

cd "$ROOT"
# rustc writes the paths of source files into the program (for panic messages), and with them the
# builder's account name, which testers have no use for. The separator is what cargo expects: paths
# may contain spaces.
export CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=cargo"$'\x1f'"--remap-path-prefix=$ROOT=openlink"
warn_personal_path() { # warn_personal_path FILE...
    for f in "$@"; do
        if grep -qaF "$HOME/" "$f"; then echo "warning: $f contains the path $HOME" >&2; fi
    done
}

CRATE_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
COMMIT="$(git rev-parse --short HEAD)"
# Only changes to what is built count (not these packaging scripts).
DIRTY="$(git status --porcelain -- crates driver Cargo.toml Cargo.lock | grep -q . && echo -dirty || true)"
VERSION="$CRATE_VERSION-$COMMIT$DIRTY"
PROTOCOL="$(sed -n 's/^pub const PROTOCOL_VERSION: u16 = \([0-9]*\);/\1/p' crates/openlink-protocol/src/lib.rs)"
OUT="$ROOT/dist/release"
STAGE="$OUT/stage"
rm -rf "$STAGE"
mkdir -p "$OUT" "$STAGE"

# Zips a staged folder, keeping the executable bits (for unzip on Linux) under a top folder.
zip_dir() { # zip_dir STAGED_DIR ARCHIVE
    python3 - "$1" "$2" <<'PY'
import os, sys, zipfile
src, out = sys.argv[1], sys.argv[2]
top = os.path.basename(src)
with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for d, dirs, files in os.walk(src):
        dirs.sort()
        for f in sorted(files):
            path = os.path.join(d, f)
            info = zipfile.ZipInfo.from_file(path, os.path.join(top, os.path.relpath(path, src)))
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(path, "rb") as fh:
                z.writestr(info, fh.read())
PY
}

version_file() { # version_file DIR PLATFORM
    {
        echo "OpenLink $VERSION ($2)"
        echo "Protocol $PROTOCOL: the desktop app, the driver and the headset app must all have it."
        echo "Built $(date -u +%Y-%m-%dT%H:%MZ) from commit $(git rev-parse HEAD)$DIRTY"
    } > "$1/VERSION.txt"
}

# The driver folder SteamVR registers: manifest, resources and the library for one platform.
driver_dir() { # driver_dir DIR BINDIR LIBRARY
    mkdir -p "$1/driver/openlink/bin/$2"
    cp -r driver/openlink/. "$1/driver/openlink/"
    cp "$3" "$1/driver/openlink/bin/$2/"
}

# ---- Linux -------------------------------------------------------------------------------------
echo "== Linux"
cargo build --release -p openlink-server -p openlink-driver
L="$STAGE/openlink-$VERSION-linux-x86_64"
mkdir -p "$L"
cp target/release/openlink "$L/openlink"
driver_dir "$L" linux64 target/release/libdriver_openlink.so
mv "$L/driver/openlink/bin/linux64/libdriver_openlink.so" "$L/driver/openlink/bin/linux64/driver_openlink.so"
# Debug info is large; the symbols stay, so crash stacks still name functions.
strip --strip-debug "$L/openlink" "$L/driver/openlink/bin/linux64/driver_openlink.so"
warn_personal_path "$L/openlink" "$L/driver/openlink/bin/linux64/driver_openlink.so"
cp scripts/release/install-driver.sh scripts/release/README-linux.txt "$L/"
mv "$L/README-linux.txt" "$L/README.txt"
chmod +x "$L/openlink" "$L/install-driver.sh"
version_file "$L" linux-x86_64
# Weak symbols (std's pidfd calls) are used only where present, so they do not count.
GLIBC="$(objdump -T "$L/openlink" "$L/driver/openlink/bin/linux64/driver_openlink.so" | grep -v ' w ' | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)"
echo "Needs glibc ${GLIBC#GLIBC_} or newer, and PipeWire 0.3.49 or newer." >> "$L/VERSION.txt"
rm -f "$OUT/openlink-$VERSION-linux-x86_64.zip"
zip_dir "$L" "$OUT/openlink-$VERSION-linux-x86_64.zip"

# ---- Quest -------------------------------------------------------------------------------------
echo "== Quest"
scripts/build-quest.sh
cp target/quest/openlink.apk "$OUT/openlink-$VERSION-quest.apk"

rm -rf "$STAGE"
echo
ls -l "$OUT"/openlink-"$VERSION"-*
