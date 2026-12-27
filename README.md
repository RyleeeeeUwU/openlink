# OpenLink

Zero compromises, high performance, SteamVR native PCVR streamer for Meta Quest headsets

## Why

Streaming SteamVR to a standalone headset today means compromises.
Oculus (Meta Quest) Link has the worst encoding performance your GPU will ever see.
Steam Link is closed source and pretty broken, with issues that have existed since forever.
Virtual Desktop is Windows-only and predicts controllers on the headset, which is bad for Beat Saber.
ALVR works situationally and it's just a pain to deal with.

OpenLink aims for:

- **Cross-platform:** Windows and Linux are equal targets
- **Drop-in replacement for Oculus Link:** Predictions and controller tracking behave exactly
  the same as they would on Link. Perfect for Beat Saber players!
- **A real SteamVR headset:** the driver sits in SteamVR's direct mode, so games, the dashboard
  and overlays behave as on a native SteamVR headset.
- **Super high performance zero-copy hardware encoding** on every GPU vendor.
- **Open source** (GPL-3.0): a new codebase, not derived from any other streamer.

## Current status: ✅ Perfectly functional! Open beta
See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Road to 1.0.0

What 1.0.0 needs, and where each operating system stands. The Quest app is the same for both, so
headset-side rows only differ where the PC side does.

✅ Done · 🟡 Partial · 📋 Planned · ❔ Untested

| Feature | Windows | Linux |
|---|---|---|
| Audio and video streaming | ✅ Done (Steam virtual audio) | ✅ Done |
| Wi-Fi streaming | ✅ Done | ✅ Done |
| Wired streaming (USB) | ✅ Done | ✅ Done |
| PC hotspot | ✔️ Experimental | ❌ Not working yet |
| SteamVR dashboard | ✅ Done | ✅ Done (laptops: Steam on the streaming GPU) |
| SteamVR throttling behavior support | ✅ Done | ✅ Done |
| Motion smoothing | ✔️ Experimental | ✔️ Experimental |
| High performance | ✅ High encoding performance | ✅ Unbelievable encoding performance |
| Guided GUI setup | ✅ Done; likely not final | ✅ Done; likely not final |
| Better GUI | ✅ Done | ✅ Done |
| Runs in the background | ✅ Done | ✅ Done |
| Quest GUI | 🟡 Simple status text | 🟡 Simple status text |
| AMD GPU support | ✅ Done | ✅ Done |
| NVIDIA GPU support | ✅ Done | ✅ Done |
| Battery status in SteamVR | ✅ Done | ✅ Done |
| Quest boundary and floor in SteamVR | ✅ Done | ✅ Done |
| Correct headset model in SteamVR and games | ✅ Done | ✅ Done |
| Refresh rate picked live in SteamVR or the desktop app | ✅ Done | ✅ Done |
| Statistics screen | ✅ Done | ✅ Done |
| "Gather logs" for bug reports | ✅ Done | ✅ Done |

On a laptop with two GPUs (Linux), Steam must run on the GPU OpenLink streams from, or SteamVR's
dashboard and overlays are invisible; see GPU support above.

After 1.0.0: H.264 and AV1 encoding, and automatic detection of the refresh rates and
resolutions the headset supports. A Steam Frame or Pico client is not planned.

## Reporting a problem

Press **Gather logs** in the desktop app, make the problem happen, then press
**Stop gathering**. Everything from in between is packed into
`Downloads/openlink-logs-<date>.zip`: OpenLink's log (at debug level), its status once a
second, SteamVR's and Steam's logs, the headset's log (sent over the stream; no developer mode
needed, and with `adb` the whole headset's log too), crash dumps, system logs (on Windows also the
last week's crashes of OpenLink and SteamVR, so gathering after a crash helps too), and a description
of the PC (GPUs and drivers, audio, network and Wi-Fi, processes). It can contain user,
computer and network names and the Steam account name, so send it to the developers only.
Without a window: `openlink --headless --gather-logs SECONDS`.

## Controller prediction

A picture reaches the eyes some 60 ms after the controllers it shows were measured, so SteamVR
draws them where they are expected to be by then. The desktop app's Tracking page offers two
ways to expect, and switches between them at once, even in a game:

- **Oculus Link** (default): a 1 to 1 replica of Oculus Link's prediction, measured from Link
  itself. It hides the latency best, which is what Beat Saber needs, and like Link's it goes a
  little too far when a fast swing stops or turns.
- **Precise**: the prediction OpenLink 0.2.0 first came with. It looks less far ahead and allows
  for the hand slowing down, so controllers stay closer to where the hand really went and barely
  overshoot, but trail it a little more in fast swings.

## USB cable and Wi-Fi

**Wi-Fi.** Pick "Wi-Fi" in the desktop app and save. The headset finds the PC by LAN
broadcast; to point it at a specific PC instead, run
`adb shell setprop debug.openlink.server 192.168.1.10`. For a clean stream:

- Connect the PC to the router by Ethernet and the headset over 5 GHz or 6 GHz Wi-Fi, ideally in
  the same room as the access point.
- Start around 150 Mbps and raise the bitrate while the stream stays free of stutter and
  artifacts. With adaptive bitrate on (the default) the setting is the most the stream uses: it
  backs off while the network loses or delays video, and the statistics window shows where it
  is holding. Error correction (also on by default) rebuilds the occasional lost packet.

**USB cable.** The default. Plug the headset into the PC and start the app on it. It tries the
cable before it looks on the LAN, in up to two ways:

- **USB network link** (no developer mode): the app asks Horizon OS for the cable as a network
  link; the headset asks you once to allow it. The PC sees a new network adapter (Windows 11
  has the driver built in; Windows 10 needs the inbox UsbNcm driver bound by hand). Needs a
  Horizon OS version with USB networking for apps (2.4/2.5 and later). Windows treats this link
  as a public network and its firewall keeps the headset out unless `openlink` is allowed there:
  if the Setup page marks **Windows Firewall**, press **Allow**.
- **ADB** (developer mode, USB debugging allowed), only with "ADB fallback" ticked below "USB
  cable": the desktop app runs `adb reverse` on every connected headset, if it finds `adb`
  (`ADB`, `PATH`, then the Android SDK's `platform-tools`), and whichever way is up first is
  used. Unticked, OpenLink never looks for `adb` and only the USB network link connects.

The status line shows which is in use, or what is missing. This mode is wired only: headsets on
Wi-Fi are ignored.

- A cable does not lose packets: error correction costs its 5% of parity and nothing else.
- Use a USB 3 cable and port. The USB network link reaches hundreds of Mbit/s on USB 3; through
  ADB, its throughput rather than the cable's sets how high the bitrate can go, and USB 2 tops
  out well below the default 200 Mbit/s either way.
- After switching between the modes, the headset app needs 15 seconds without its PC before it
  looks for it another way; restarting it is quicker.

## PC hotspot (Experimental)

Windows only for now: the Linux version does not work yet, so the option is hidden there.

Pick "PC hotspot" in the desktop app, choose the band (5 or 6 GHz) and the wireless card, and
save. The PC starts a Wi-Fi network called "OpenLink streaming"; its password is shown in the
window. On the headset, once: Settings > Wi-Fi, choose "OpenLink streaming" and type the
password (no developer mode needed). The headset remembers it, so afterwards it only has to be
on that network when the OpenLink app starts. The PC shares its own connection over the
hotspot, so the headset keeps internet access.

- The hotspot runs only while this mode is saved and the desktop app runs: it stops when
  the mode changes or the app exits (also on Ctrl+C), and one left behind by a crash is
  stopped the next time the app starts. Headsets on other networks are ignored in this mode.
- **Windows** uses the Mobile Hotspot (Wi-Fi Direct), which needs the PC connected to some
  network to share (Ethernet or Wi-Fi). On Windows 11 24H2 and later the hotspot's settings
  apply to OpenLink's session only; on earlier versions OpenLink sets the Mobile Hotspot's
  saved settings while it runs and puts the old ones back after. Windows' "turn off after 5
  minutes without devices" is disabled while it runs.
- A card that is also connected to a router can usually host only on the router's band and
  channel; Windows then refuses the other band (an Intel AX211 on a 5 GHz router refuses 6 GHz).
  A second card (a USB Wi-Fi adapter) or a wired PC avoids that. 6 GHz needs a Wi-Fi 6E card
  and driver that can host on it, and a Quest 3 or 3S.
- **Linux** (not offered yet: it does not work) would use NetworkManager (`nmcli`), 5 GHz only:
  NetworkManager cannot pick the 6 GHz band.
- `openlink --hotspot-selftest [5|6] [SECONDS]` starts the hotspot with the saved card and
  password, logs its network and stops it again, without changing the saved mode.

## Layout

```
crates/openlink-protocol   wire protocol, clock sync
crates/openlink-tracking   pose math + prediction policy
crates/openlink-driver     SteamVR driver (pure Rust)
crates/openlink-server     desktop app `openlink` (GUI + session)
crates/openlink-client     headset client core + `mock-headset`
crates/openlink-quest      Quest app (OpenXR, NativeActivity)
driver/openlink            SteamVR driver manifest/resources
scripts/install-driver.sh  build + register the driver (Linux)
scripts/install-driver.ps1 build + register the driver (Windows)
scripts/build-quest.sh     build (and --install) the Quest APK (Linux)
scripts/build-quest.ps1    build (and -Install) the Quest APK (Windows)
```

## License

GPL-3.0-only.
