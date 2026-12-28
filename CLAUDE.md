# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

OpenLink streams SteamVR to standalone headsets (Quest first) so they behave like a native SteamVR
headset. Rust workspace, GPL-3.0, a new codebase (not derived from ALVR). Linux is the development
platform; Windows is an equal target and works with the same pipeline, so platform code sits
behind `cfg` and every change must keep both building.

## Commands

`cargo` lives in `~/.cargo/bin`, which may not be on PATH in non-login shells.

```sh
cargo build --workspace                       # host crates (openlink-quest compiles to nothing off Android)
cargo test --workspace
cargo test -p openlink-protocol audio::tests::follows_clock_drift_without_underruns   # one test
cargo clippy -p openlink-protocol -p openlink-client -p openlink-server

scripts/install-driver.sh                     # build + register the SteamVR driver (SteamVR must be closed)
cargo run --release -p openlink-server        # desktop app `openlink` (--headless: no window)
cargo run --release -p openlink-client --bin mock-headset   # fake headset; see flags in mock_headset.rs

# Quest (ANDROID_NDK_HOME=/opt/android-ndk)
cargo ndk -t arm64-v8a -P 32 build -p openlink-quest        # type-check / build the Android lib
scripts/build-quest.sh [--install]            # signed APK, optionally install + start over adb
scripts/package.sh                            # beta archives in dist/release: Linux zip + Quest APK (no sources)
adb logcat -s OpenLink
```

- Start SteamVR from Steam (`steam steam://run/250820`), not `vrstartup.sh`.
- Rerun `scripts/install-driver.sh` after any driver change **and after any `PROTOCOL_VERSION`
  bump**: the installed driver silently ignores messages of another version.
- `scripts/build-quest.sh` only builds the Android lib; `target/release/openlink` can be stale.
- Beta archives carry `scripts/release/` (tester install scripts and READMEs) and register the
  driver from wherever they are unpacked. The Linux server defines a few libm functions itself
  (`glibc_compat.rs`) so the Arch-built binary runs on glibc 2.34+; check `VERSION.txt`.
- Server debug: `openlink --dump-video out.h265`, `openlink --encode-selftest 4128x2208 600 out.h265`.
  `openlink --convert-selftest SRC.rgba 5710x6172 3172x3428 out.gray` runs the downscale alone
  (compare with `ffmpeg ... scale=...:flags=lanczos` for sharpness; a last argument of 30 times it
  with a 30% foveation band; 3172x3428 is a Quest 3's
  SteamVR 100% and full-resolution stream size, so that source size gives the 1:1 case).
  `openlink --smooth-selftest PREVIOUS.rgba CURRENT.rgba SRC_WxH EYE_WxH out.gray [AHEAD]` runs
  motion smoothing's frame synthesis alone.
  `openlink --hotspot-selftest [5|6] [SECONDS]` starts the PC hotspot alone and stops it again.
- Quest debug properties (`adb shell setprop …`): `debug.openlink.server <ip>` (skip LAN discovery),
  `debug.openlink.freeze 1`, `debug.openlink.swap_eyes 1`,
  `debug.openlink.layer_filter none|sharpen|quality-sharpen|supersample|quality-supersample`
  (unset: the Video page's sharpening; read live).
- Server build needs PipeWire headers and clang (pipewire crate, bindgen); the video path needs
  a GPU with Vulkan Video H.265 encode.

Windows (PowerShell; MSVC toolchain, Vulkan SDK for `glslc`, which `build.rs` also finds via
`VULKAN_SDK`):

```powershell
scripts\install-driver.ps1                    # build + register the driver (SteamVR must be closed); -Remove unregisters
scripts\build-quest.ps1 [-Install]            # signed APK (SDK in ANDROID_HOME or %LOCALAPPDATA%\Android\Sdk)
scripts\package.ps1                           # beta archive in dist\release: Windows zip
Start-Process steam://run/250820              # SteamVR
cargo check --target x86_64-unknown-linux-gnu -p openlink-protocol -p openlink-driver -p openlink-client   # Linux type-check
```

- SteamVR logs: `%ProgramFiles(x86)%\Steam\logs\vrserver.txt`. Validation:
  `$env:VK_INSTANCE_LAYERS='VK_LAYER_KHRONOS_validation'`.
- The server cannot be checked for Linux from Windows (PipeWire headers), and vice versa the
  Windows code cannot be checked from Linux without the MSVC target; say so when a change was
  only built on one.

## Architecture

Three processes. Read `docs/ARCHITECTURE.md` for the reasoning behind tracking and prediction.

```
Quest app (openlink-quest + openlink-client)  ──UDP 9757──  server `openlink` (openlink-server)  ──loopback UDP 9758/9759──  SteamVR driver (openlink-driver, inside vrserver)
```

- **Driver is deliberately thin.** It runs inside `vrserver`, so a panic there kills SteamVR:
  every entry point goes through `guard()` (catch_unwind). It has no network access to the
  headset, no encoder, no UI. OpenVR C++ vtables are written by hand in `ovr.rs` (layout-tested);
  there is no C++ or bindgen.
- **Server owns everything with failure modes**: headset session, clock sync, relay to the driver,
  encoder, audio devices, egui GUI, settings (`config.rs`, JSON in the platform config dir; most
  changes apply on the next headset connection). `session.rs` runs the headset and driver
  threads; `HeadsetLink` is the handle the video and audio services use to reach the headset
  over the session's own socket.
- **GUI** (`server/src/gui/`): `mod.rs` is the window, navigation and save bar, `pages.rs` Home and
  Setup, `settings.rs` the settings pages, `widgets.rs` the building blocks (use `notice` for
  warnings: text in backticks becomes a copyable command). `setup.rs` checks what is installed and
  installs the driver; test it with `VR_PATHREG_OVERRIDE` naming a copy of `openvrpaths.vrpath`.
- **Tray** (`server/src/tray/`): closing the window destroys it but keeps the server running;
  only the tray icon's "Quit OpenLink" ends it (closing does where there is no tray). `gui::run`
  owns the winit event loop, which outlives its windows. End the waiting loop from `user_event`,
  not `about_to_wait`: winit on Windows would sleep once more first. A second start shows the
  running one's window over loopback UDP 9761.
- **Protocol crate** (`openlink-protocol`) is shared by all three. Control messages are
  `[MAGIC][PROTOCOL_VERSION][postcard]`; video (`OLVD`) and audio (`OLAU`) have their own
  datagram framing on the same headset socket, so receivers check `video::is_video` /
  `audio::parse` before decoding control messages. Bump `PROTOCOL_VERSION` on any wire change.
- **Clock domain**: the headset samples tracking at "now" (500 Hz, predicting only the head: position
  to the display, orientation 8 ms short of it, over the age `client/src/head.rs` measures); the server
  converts timestamps into the PC monotonic clock (`protocol::clock`, `time::monotonic_ns`) before
  forwarding, and the driver reports them with a negative `poseTimeOffset` so SteamVR does the
  predicting. Angular velocity is in **local** space. Controllers are real `oculus_touch` devices
  posed at the Touch raw pose (grip offset conversion in `openlink-tracking`).
- **Video (Linux)**: the HMD is an `IVRDriverDirectModeComponent`. The driver allocates the
  compositor's textures as GBM dmabufs and passes the fds to the server over an abstract-namespace
  SEQPACKET socket (`video_ipc`); the server imports them into Vulkan, converts to NV12 and encodes
  H.265 with Vulkan Video, zero-copy. Each frame carries the pose it was rendered with (its
  layer's `mHmdPose`, SteamVR's own layer included: measured exact with `mock-headset
  --poses-out`; an old one-frame "staleness" correction made the dashboard swim) and the Quest
  reprojects from it. The headset reports display timing back so the server paces SteamVR's vsync and
  photon latency to it. Driver and server pick the same GPU (`openlink_protocol::gpu`: H.265
  encode, discrete first; `OPENLINK_RENDER_NODE` overrides) and the driver points SteamVR at it
  with `Prop_GraphicsAdapterLuid_Uint64` (first 8 bytes of the Vulkan `deviceUUID`). The
  dashboard's and overlays' clients (`steamwebhelper`, `vrwebhelper`) inherit Steam's
  environment, not vrserver's: on a hybrid laptop Steam itself must run its OpenGL and Vulkan
  on that GPU or the dashboard is invisible (`server/src/steamvr_gpu.rs` detects it). On NVIDIA,
  applications' images arrive as opaque Vulkan fds, not dmabufs (`import.rs` checks which).
- **Video (Windows)**: same component, but the driver creates D3D11 textures with legacy shared
  handles (`direct_mode/windows.rs`; Linux allocation is in `direct_mode/linux.rs`) and signals
  a shared `ID3D11Fence` per frame after acquiring SteamVR's sync texture. `video_ipc` runs over
  loopback TCP 9760. The server opens the textures with D3D11 and copies each frame into
  NT-handle textures imported into Vulkan (`video/d3d.rs`). AMD's Windows driver needs the
  session reset in the first frame's coding scope, ignores Vulkan's bitrate (so there
  `encode.rs` sets QP per frame through CBR's min/max QP, `SoftRateControl`; its constant-QP
  mode is 3x slower) and always writes SAO slice syntax (so the SPS enables SAO). NVIDIA needs a
  16x16 minimum coding block and LOW_LATENCY tuning to be fast (44 → 5.7 ms per full frame).
  NVIDIA's CBR takes at most 120 Mbit/s, so a higher setting turns it off for a bounded
  `SoftRateControl` (`own_rate_above_max`; not yet run on an NVIDIA GPU).
  These per-vendor choices live in `encode::Quirks`, keyed on the Vulkan vendor ID. Windows,
  and AMD and NVIDIA on Linux, pipeline encodes (`Quirks::pipelined`: two source images, a
  finisher thread). Never time
  `--encode-selftest` while a stream is running: both share the video engine. Check any encoder change's output with FFmpeg
  (`ffmpeg -err_detect +bitstream -i out.h265 -f null -`): the Quest decoder only says
  "Unsupported input buffer".
- **Motion smoothing**: SteamVR only passes the setting to a direct mode driver. The driver
  (`smoothing.rs`, `direct_mode.rs`) holds a slow game at half rate in `PostPresent` and resends
  its last frame for the vsyncs it misses; the server synthesizes those (`video/motion.rs`).
  Keep the HMD's tracking system name `oculus`, although SteamVR's settings page then hides the
  smoothing switch (hence ours on the Video page): with `Oculus` ScoreSaber lists the headset as
  unknown. Ours is off by default and overrules SteamVR's flags while off.
- **Controller prediction** (Tracking page, `PredictionMode`): "Oculus Link"
  (`tracking/src/swing.rs`, the default) replicates Link's measured prediction and was judged
  perfect on a headset; do not tune it. "Precise" (`precise.rs`) is the first 0.2.0's, kept
  verbatim.
- **Audio**: 48 kHz s16 PCM in 5 ms datagrams both ways, with an adaptive `JitterBuffer`
  (`protocol/src/audio.rs`) on each receiver. Linux server creates PipeWire `Audio/Sink` and
  `Audio/Source` streams named "OpenLink" only while a headset is connected
  (`server/src/audio/pipewire.rs`); platform-neutral logic is in `audio::Bridge`. Windows
  (`audio/windows.rs`, WASAPI) cannot create devices: the GUI's Install button creates Steam's
  signed "Steam Streaming Speakers/Microphone" devices from the driver store, or from Steam's
  own copy in `Common Files\Steam\drivers` where it was never staged (`audio/install.rs`,
  `openlink --install-audio-devices` run elevated); the server loopback-captures the default
  output and plays the mic into Steam Streaming Microphone, and the driver (`driver/src/audio.rs`)
  names both as the HMD's audio devices so SteamVR switches Windows to them.
  Its two ends must have the same format or voices come out deep; the server sets them
  (`audio/policy.rs`, undocumented IPolicyConfig).
- **What blocks the headset**: `firewall.rs` reads Windows Firewall's rules and corrects them on a
  click (`openlink --allow-firewall`, elevated through `elevate.rs`); `vpn.rs` notices VPNs and runs
  NordVPN's or Mullvad's own command on a click, never unasked.
- UDP sockets are bound with `protocol::net::bind_udp`: on Windows it disables
  `SIO_UDP_CONNRESET`, without which a send to a not-yet-running peer fails the next receive.
  Quest uses AAudio (`quest/src/audio.rs`) and requests `RECORD_AUDIO` via JNI.
- **USB cable** ("USB cable" setting, the default): the headset tries Horizon OS's USB network link (NCM, no
  developer mode; `quest/src/usb_net.rs`, IPv6 link-local, discovery to `ff02::1`), then ADB
  (`adb reverse` TCP 9757 tunnelling the datagrams, `protocol/src/usb.rs`, `client::UsbTunnel`),
  which the PC only offers with "ADB fallback" ticked (`usb_adb`, off by default).
  `server/src/usb.rs` relays both into the session from loopback, so the session sees a loopback
  headset and ignores LAN ones in this mode. `mock-headset --usb-network IFINDEX` / `--usb`
  test them without a headset.
- **PC hotspot** ("PC hotspot" setting, `server/src/hotspot/`): the PC hosts "OpenLink
  streaming" on a chosen card and band (Windows Mobile Hotspot via WinRT
  `NetworkOperatorTetheringManager`). Windows only for now (`hotspot::SUPPORTED`): the Linux
  `nmcli` AP backend does not work yet, so Linux hides the option, loads a saved hotspot mode
  as the default mode and refuses `--hotspot-selftest`; `linux.rs` stays built for crash cleanup. The headset joins it from its
  own Wi-Fi settings and discovers the PC as on any LAN; the session ignores other networks in
  this mode. The hotspot must never outlive the app: dropped after the window and tray, Ctrl+C/signal
  handlers, and a marker file for crash cleanup.
- **Headset client** (`openlink-client`) is platform-independent: the `TrackingSource` trait is the
  seam between the OpenXR implementation (`openlink-quest/src/tracking.rs`) and `mock-headset`,
  which exercises the whole PC side without a headset.
- **Quest app** (`openlink-quest`, `#![cfg(target_os = "android")]`): NativeActivity + OpenXR on the
  main thread, with tracking/network, decoder (AMediaCodec) and audio threads beside it. Those
  live as long as one connection: after 15 s without the PC (`client::status`) the app shows its
  status text (`status.rs`) and searches again.
- **Icons** are made from `assets/logo.svg` by `scripts/make-icons.py` and checked in; `build.rs`
  puts the .ico into the .exe, the build scripts compile `quest/android/res` into the APK.

## Conventions

- Comments and docs explain *why* (measurements, SteamVR quirks) in full sentences; keep that
  style, and update `README.md`'s status table, `docs/GUIDE.md` (the settings explained for users)
  and `docs/ARCHITECTURE.md` when behaviour changes. `README.md`'s troubleshooting repeats the
  testers' READMEs in `scripts/release/`: change both.
- Linux-only modules are gated with `#[cfg(target_os = "linux")]`, Windows-only with
  `#[cfg(windows)]`; code both platforms share is gated `any(target_os = "linux", windows)`.
