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
- **SteamVR predictions:** the headset samples poses at "now" and SteamVR
  does the predicting, as it does for Index controllers. No floppy sabers!
- **A real SteamVR headset:** the driver sits in SteamVR's direct mode, so games, the dashboard
  and overlays behave as on a native SteamVR headset.
- **Super high performance zero-copy hardware encoding** on every GPU vendor.
- **Open source** (GPL-3.0): a new codebase, not derived from ALVR.

## Current status: 🟡 Functional, with caveats
**Playable:** PCVR games run well on a VR Ready PC with a Quest 3 over Wi-Fi and USB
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
| PC hotspot (wireless, no router) | ✅ Done | ❌ Not working yet (hidden on Linux) |
| SteamVR dashboard | ✅ Done | ✅ Done (laptops: Steam on the streaming GPU) |
| SteamVR throttling behavior support | ✅ Done | ✅ Done |
| Motion smoothing (off by default) | 🟡 Works with a simulated headset, not yet tried on a real one | ❔ Untested (same code, server not built there yet) |
| High performance | ✅ High encoding performance | ✅ Unbelievable encoding performance |
| Guided GUI setup | 🟡 Setup page checks and installs what the PC needs; pairing the headset is not guided yet | 🟡 Same, not yet tried on Linux |
| Better GUI | ✅ Done | ❔ Untested (same code) |
| Runs in the background (system tray) | ✅ Done | ❔ Untested |
| Quest GUI | 🟡 Status text while no PC is connected | 🟡 Same |
| AMD GPU support | ✅ Done | ✅ Done |
| NVIDIA GPU support | ✅ Done | ✅ Done |
| Battery status in SteamVR | ✅ Done | ✅ Done |
| Quest boundary and floor in SteamVR | ✅ Done | ✅ Done |
| Correct headset model in SteamVR and games | ✅ Done | ✅ Done |
| Refresh rate picked live in SteamVR or the desktop app | ✅ Done | ✅ Done |
| Statistics screen | ✅ Done | ✅ Done |
| "Gather logs" for bug reports | ✅ Done | ✅ Done |

What the rows mean:

- **Audio and video streaming:** H.265 through Vulkan Video, zero-copy from SteamVR, with frame
  pacing locked to the headset's display; SteamVR's laser and overlays are drawn over games.
  Audio is uncompressed 48 kHz PCM with an adaptive jitter buffer and echo cancellation on the
  headset mic. Linux gets "OpenLink" PipeWire output and microphone devices while a headset is
  connected. Windows cannot create audio devices without a kernel driver, so there the desktop
  app installs the virtual speakers and microphone that come with Steam, and SteamVR switches
  to them while it runs (see [Windows](#windows)).
- **Wired streaming:** the desktop app's "USB cable" setting, the default, streams over the
  headset's USB cable, and only over it: as a USB network link (Horizon OS's USB networking, no
  developer mode) or, if "ADB fallback" is ticked too, through `adb` on headsets in developer
  mode. See [USB cable and Wi-Fi](#usb-cable-and-wi-fi).
- **PC hotspot:** the "PC hotspot" setting has the PC host a Wi-Fi network of its own,
  "OpenLink streaming", on one of its wireless cards (5 or 6 GHz), and the headset streams over
  it with no router in between. Windows only for now. See [PC hotspot](#pc-hotspot).
- **SteamVR throttling behavior:** the behavior chosen in SteamVR's per-app settings is applied
  to the stream.
- **Motion smoothing:** off unless switched on on the desktop app's Video page. (SteamVR's own
  settings show it as not supported, because they do so for any headset that goes by the name
  Link uses, which games need to recognise it. While OpenLink's switch is on, per-app choices
  made there earlier still apply.) A game that cannot keep up with the headset is held at half its refresh rate, and the
  desktop app synthesizes every other frame from the motion in the game's last two. The
  statistics window shows how many. Expect small distortions around the edges of fast objects.
- **High performance:** measured on an RX 6800 under Windows: convert 1–1.6 ms and encode
  10.3 ms per frame, overlapped (3.3 ms encode with foveated encoding). An RTX 4060 Laptop GPU
  encodes a full-size frame (4128x2208, 120 Mbit/s) in 5.7 ms (`--encode-selftest`). The
  present-to-photon latency of a Quest 3 at 90 Hz and 160 Mbit/s (RX 6800, Windows) is 27 ms over
  a USB cable and 30 ms over Wi-Fi 6. Every
  frame carries Reed-Solomon parity (5% on a clean link, up to 40% while it loses packets), so
  the headset rebuilds lost packets instead of freezing until the next keyframe: with 2% of the
  packets thrown away at random, 85% of frames needed rebuilding and 6 in 3400 could not be.
  Adaptive bitrate backs off while the network loses or delays video and returns to the bitrate
  setting once it is clean, without a keyframe.
- **Guided GUI setup:** the desktop app's Setup page shows whether SteamVR, the OpenLink driver
  and (on Windows) Steam's streaming audio devices are installed and working, and installs what
  is missing. Its driver button registers the driver that came with the app and removes every
  older OpenLink driver from SteamVR (their files stay). It also says when SteamVR turned the
  driver off after a crash. Walking through pairing the headset is still to come.
- **Better GUI:** the `openlink` window shows the driver, the headset and how it is connected,
  its battery, the stream and its latency, and what to do next. Warnings say what to do and have
  a Copy button, as does any command in them. Video, audio (with level meters), tracking and
  connection settings have a page each; details are in the statistics window.
- **Runs in the background:** closing the window leaves OpenLink in the system tray, still
  streaming; the window itself is gone and costs nothing. Click the icon to open it again (so
  does starting OpenLink once more), or right-click it and pick "Quit OpenLink" to end it. On
  Linux this needs a desktop with a tray: KDE Plasma has one, GNOME needs the AppIndicator
  extension (Ubuntu ships it). Without one, closing the window still quits.
- **Quest GUI:** while no PC is connected, the app says in the headset that OpenLink is running
  and waiting, and for a moment how it is connecting once it finds one. The text is gone while
  the stream runs, and comes back 15 seconds after the PC was last heard. There is no pairing or
  settings screen yet.
- **GPU support:** any GPU whose driver has Vulkan Video H.265 encode should work. AMD is
  verified on both systems; on Linux, AMD encodes now overlap the next frame's convert as on
  Windows and NVIDIA (not yet measured on an AMD GPU). NVIDIA's Windows driver (596.49, RTX 4060 Laptop GPU) passes the
  encoder self-test at 5.7 ms per full-size frame and streams to a Quest 3 at 90 fps, 0 lost;
  there SteamVR's compositor does not wait for vsync on its own, so the driver holds it in
  `PostPresent`. NVIDIA's Linux driver (620.73, same GPU, EndeavourOS) streams SteamVR and
  OpenXR games to a Quest 3 over USB at 90 and 120 Hz, 0 lost (foveated: convert 2-2.7 ms
  and encode 5.4-7.2 ms, overlapped). On a laptop with an integrated GPU too, OpenLink picks
  the GPU that can encode (discrete first) and has SteamVR render there, with no PRIME
  variables in SteamVR's launch options (`OPENLINK_RENDER_NODE=/dev/dri/renderD129` in the
  environment of Steam and the desktop app overrides the choice). SteamVR's dashboard and
  overlays are drawn by Steam's own processes, which must use that GPU too or stay invisible:
  start Steam with `__NV_PRIME_RENDER_OFFLOAD=1 __GLX_VENDOR_LIBRARY_NAME=nvidia
  __VK_LAYER_NV_optimus=NVIDIA_only MESA_VK_DEVICE_SELECT=10de:28a0! steam` (the IDs are the
  GPU's, as `lspci -nn` shows them; the desktop app shows the exact command when it sees the
  problem), then SteamVR from Steam. Intel is not tested yet.
- **Headset model:** the headset and controllers are named as Meta's own driver (Link) names
  them, with the Quest status icons, so SteamVR and games see e.g. a Meta Quest 3 with Touch
  Plus controllers. The controllers are the ones actually in use (Touch, Touch Plus or Touch
  Pro, from the OpenXR interaction profile), not guessed from the headset.
- **Battery status:** the headset's and both controllers' charge in the SteamVR dashboard (and
  the desktop app), sent every 5 s. The headset's comes from Android's `BatteryManager`; the
  controllers' only from runtimes with `XR_EXT_interaction_profile_battery_state_display`, and
  without it they show no battery rather than a wrong one. Meta's runtime does not offer that
  extension, and the system service that knows the controllers' charge refuses other apps, so
  on a Quest only the headset's battery shows until Meta adds it.
- **Refresh rate:** 72 to 120 Hz, plus 144, 165, 207 and 240 Hz on a Quest 3 (Horizon OS v2.7
  or later; 240 Hz only in developer mode with display scaling on). The Quest runtime does not
  list the higher rates but accepts them when asked; the stream uses the closest rate the
  headset accepts. The rates are offered in SteamVR's video settings like a native headset's,
  and picking one there or in the desktop app switches the headset, the encoder and SteamVR
  at once; the two settings follow each other. A rate forced on the headset
  (`debug.oculus.refreshRate`, set by tools such as Singularity) overrides every app's request,
  so the headset stays at it until it is set back to 0 and OpenLink restarted.
- **Statistics screen:** the "Statistics" button opens a window that follows a frame through
  every stage, so a problem can be pinned on one: present-to-photon latency split into the
  PC (convert and encode), the network, the headset's decoder queue, decoding and display; the
  game's GPU time, frame interval and latency from SteamVR's frame timing, and new versus
  repeated frames; the encoder's GPU, bitrate against the setting, frame sizes, keyframes and
  convert/encode times; frames lost on the network, dropped waiting for a keyframe or by an
  overloaded decoder; the connection (Wi-Fi, or USB as network link or ADB), clock sync,
  tracking and the headset's battery. A summary at the top names what does not keep up, graphs
  show the last two minutes, and the app's log is there too (on Windows the app no longer opens
  a terminal; started from one, it still logs to it).

On a laptop with two GPUs (Linux), Steam must run on the GPU OpenLink streams from, or SteamVR's
dashboard and overlays are invisible; see GPU support above.

Already working on both systems: tracking (head and controllers, predicted by SteamVR),
buttons, haptics, the SteamVR dashboard and overlays, and foveated encoding. SteamVR's 100%
is the panel enlarged for the lens, like a native headset's (Quest 3: 3172×3428 per eye), and
the stream's "Center resolution" is relative to it: at 100% the center of view is streamed
1:1, as sharp as the lens shows it, while foveation squeezes the edges (default 25%: a
1746×1886 picture per eye, smaller than the panel). Where a high center resolution with
little foveation makes a picture the headset cannot decode, it is limited to the most that it
can, and the settings page says so. SteamVR's render resolution setting
supersamples on top. On Windows, check SteamVR's render resolution if the picture looks softer
than on Linux.

After 1.0.0: H.264 and AV1 encoding, and automatic detection of the refresh rates and
resolutions the headset supports. A Steam Frame or Pico client is not planned.

## Beta archives

`scripts/package.sh` (Linux) builds `dist/release/openlink-<version>-linux-x86_64.zip` and
`openlink-<version>-quest.apk`; `scripts\package.ps1` (Windows) builds the Windows zip. Each zip
holds the desktop app, the SteamVR driver, an install script that registers the driver from
where the folder is unpacked, and a README for testers (`scripts/release/`); no source code.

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
- Start around 150–200 Mbps and raise the bitrate while the stream stays free of stutter and
  artifacts. With adaptive bitrate on (the default) the setting is the most the stream uses: it
  backs off while the network loses or delays video, and the statistics window shows where it
  is holding. Error correction (also on by default) rebuilds the occasional lost packet.

**USB cable.** The default. Plug the headset into the PC and start the app on it. It tries the
cable before it looks on the LAN, in up to two ways:

- **USB network link** (no developer mode): the app asks Horizon OS for the cable as a network
  link; the headset asks you once to allow it. The PC sees a new network adapter (Windows 11
  has the driver built in; Windows 10 needs the inbox UsbNcm driver bound by hand). Needs a
  Horizon OS version with USB networking for apps (2.4/2.5 and later). If Windows asks whether
  `openlink` may use the new (public) network, allow it.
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

## PC hotspot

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

## Try it without a headset (Linux)

```sh
cargo test --workspace
scripts/install-driver.sh                       # builds and registers dist/openlink with SteamVR
cargo run --release -p openlink-server          # the desktop app
cargo run --release -p openlink-client --bin mock-headset
# now start SteamVR: an OpenLink HMD and two Touch controllers appear, swinging
```

While the mock headset runs, the PC has "OpenLink" audio devices: what plays on the output is
logged by the mock (`--audio-out PATH` saves it), and `--mic-tone` feeds a 440 Hz tone into the
microphone.

Start SteamVR from Steam (or `steam steam://run/250820`), not by running `vrstartup.sh` directly. Without
Steam's runtime launcher service, `vrcompositor` cannot start.

`scripts/install-driver.sh --remove` unregisters the driver.

## Play on a Quest (Linux)

Needs a GPU with Vulkan Video H.265 encode (e.g. RADV on RX 6000+, or NVIDIA's driver, tested
on an RTX 4060), PipeWire (building needs its headers and clang), and the Quest in developer
mode on the same LAN as the PC. With two GPUs, the one that can encode (discrete first) is
used: the driver's log in `vrserver.txt` names it ("streaming from ...").

```sh
# once: Android toolchain (Arch) and the Rust target
sudo pacman -S --needed android-tools android-udev jdk17-openjdk
yay -S android-sdk-cmdline-tools-latest android-sdk-build-tools android-platform-34 android-ndk
rustup target add aarch64-linux-android && cargo install cargo-ndk

scripts/install-driver.sh
scripts/build-quest.sh --install                # builds, installs and starts the app over USB
cargo run --release -p openlink-server          # the desktop app
steam steam://run/250820                        # SteamVR
```

The app asks for the microphone permission on first start (or
`adb shell pm grant org.openlink.quest android.permission.RECORD_AUDIO`). To hear the game in the
headset and use its microphone, pick the "OpenLink" output and input devices in the PC's sound
settings; the choice is remembered for the next connection. Both can be turned off in the desktop
app.

The app finds the server by LAN broadcast. To point it at a specific PC instead:
`adb shell setprop debug.openlink.server 192.168.1.10`. Logs: `adb logcat -s OpenLink`.

`openlink --dump-video out.h265` also writes the stream to a file; `openlink --encode-selftest
4128x2208 600 out.h265` exercises the encoder without SteamVR.

## Windows

Needs a GPU whose Windows driver has Vulkan Video H.265 encode (tested: AMD RX 6800, driver
26.11.2; encoder only: NVIDIA RTX 4060 Laptop GPU, driver 596.49), Rust with the MSVC toolchain, and the Vulkan SDK (for `glslc`;
`winget install KhronosGroup.VulkanSDK`). In PowerShell:

```powershell
cargo test --workspace
scripts\install-driver.ps1                      # builds and registers dist\openlink with SteamVR
cargo run --release -p openlink-server          # the desktop app
cargo run --release -p openlink-client --bin mock-headset   # or the Quest app
Start-Process steam://run/250820                # SteamVR
```

Allow `openlink` through Windows Firewall when asked (the headset reaches it on UDP 9757).
`scripts\install-driver.ps1 -Remove` unregisters the driver.

To build and install the Quest app from Windows, with the headset in developer mode on USB:

```powershell
# once: JDK, Android SDK + NDK (sdkmanager is in the SDK's cmdline-tools), Rust target, cargo-ndk
winget install Microsoft.OpenJDK.17
# sdkmanager.bat splits arguments at ';', so the packages go in a file
Set-Content packages.txt "build-tools;35.0.1`nplatforms;android-34`nndk;30.0.16248370"
sdkmanager --package_file=packages.txt
rustup target add aarch64-linux-android; cargo install cargo-ndk

scripts\build-quest.ps1 -Install                # builds, installs and starts the app over USB
```

It looks for the SDK in `ANDROID_HOME` or `%LOCALAPPDATA%\Android\Sdk`. An app built on another
machine is signed with that machine's debug key and must be uninstalled first
(`adb uninstall org.openlink.quest`), unless both use the same `~/.android/debug.keystore`.

Audio differs from Linux because Windows cannot create audio devices without a signed kernel
driver. OpenLink uses the two virtual devices Steam ships for Remote Play instead: if the
desktop app's Setup page says they are missing, press **Install** (Windows asks for
administrator rights once). Their driver comes from Windows' driver store or, on PCs where Steam
never added it there, from the copy that Steam's own installer unpacks. While SteamVR runs it makes **Steam Streaming Speakers** the default
output, which the app streams to the headset, and **Microphone (Steam Streaming Microphone)** the
default microphone, which carries the headset's; SteamVR's Audio settings can change either, and
Windows' own defaults come back when SteamVR exits. Restart SteamVR after installing them. The
"Microphone output device" setting can name another output device instead, such as a virtual audio
cable's ("CABLE Input" for [VB-CABLE](https://vb-audio.com/Cable/)).

## License

GPL-3.0-only.
