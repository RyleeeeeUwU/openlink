#!/usr/bin/env bash
# Registers (or with --remove unregisters) the OpenLink SteamVR driver that comes in this
# folder. SteamVR loads it from where it is, so run this again if you move the folder.
#
#   ./install-driver.sh            # register
#   ./install-driver.sh --remove   # unregister
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
driver="$here/driver/openlink"

# SteamVR: $STEAMVR_PATH, else the usual Steam folders (native and Flatpak), else any Steam
# library listed in libraryfolders.vdf.
find_steamvr() {
    if [[ -n "${STEAMVR_PATH:-}" ]]; then echo "$STEAMVR_PATH"; return; fi
    local roots=(
        "$HOME/.steam/steam" "$HOME/.steam/root" "$HOME/.local/share/Steam"
        "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam"
    )
    local libs=()
    for r in "${roots[@]}"; do
        libs+=("$r")
        if [[ -f "$r/steamapps/libraryfolders.vdf" ]]; then
            while IFS= read -r p; do libs+=("$p"); done < <(sed -n 's/^\s*"path"\s*"\(.*\)"/\1/p' "$r/steamapps/libraryfolders.vdf")
        fi
    done
    for l in "${libs[@]}"; do
        if [[ -x "$l/steamapps/common/SteamVR/bin/vrpathreg.sh" ]]; then echo "$l/steamapps/common/SteamVR"; return; fi
    done
}

steamvr="$(find_steamvr)"
if [[ -z "$steamvr" ]]; then
    echo "SteamVR not found. Install it from Steam, or set STEAMVR_PATH to its folder." >&2
    exit 1
fi
vrpathreg="$steamvr/bin/vrpathreg.sh"

if [[ "${1:-}" == "--remove" ]]; then
    "$vrpathreg" removedriver "$driver"
    echo "OpenLink driver unregistered."
    exit 0
fi

if pgrep -x vrserver >/dev/null; then
    echo "SteamVR is running; close it first, then run this again." >&2
    exit 1
fi

"$vrpathreg" adddriver "$driver"
echo "OpenLink driver registered from $driver"
echo "Now start ./openlink, then SteamVR (from Steam)."
