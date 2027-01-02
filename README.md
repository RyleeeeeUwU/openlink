<p align="center">
  <b>English</b> · <a href="README.ru.md">Русский</a>
</p>

<p align="center">
  <img src="docs/images/banner.png" alt="OpenLink: native SteamVR streaming for Meta Quest" width="800">
</p>

<p align="center">
  <a href="https://github.com/RyleeeeeUwU/openlink/releases/latest"><img src="https://img.shields.io/github/v/release/RyleeeeeUwU/openlink?label=open%20beta&color=3b6fe0" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/PC-Windows%20%7C%20Linux-3b6fe0" alt="Runs on Windows and Linux">
  <img src="https://img.shields.io/badge/headset-Quest%202%20%7C%203%20%7C%203S-3b6fe0" alt="For Quest 2, 3 and 3S">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-3b6fe0" alt="License: GPL-3.0"></a>
</p>

<p align="center">
  <b>Zero compromises, high performance PCVR streaming that behaves like a real SteamVR headset.</b>
</p>

<p align="center">
  <a href="https://github.com/RyleeeeeUwU/openlink/releases/latest"><b>Download</b></a> ·
  <a href="#getting-started">Getting started</a> ·
  <a href="#troubleshooting">Troubleshooting</a> ·
  <a href="#status">Status</a> ·
  <a href="docs/GUIDE.md">Guide</a>
</p>

<p align="center">
  <img src="docs/images/app-video.png" alt="The desktop app's Video page: refresh rate, motion smoothing, resolution, foveated encoding, sharpening and bitrate" width="720">
</p>

## Features

- **Feels like Oculus Link.** Controller prediction is a 1 to 1 replica of Link's. Perfect for
  Beat Saber players!
- **A real SteamVR headset.** Games, the dashboard and overlays behave as on a native one.
- **Fast.** Zero-copy hardware encoding on AMD and NVIDIA. From the game handing over a frame to the
  headset showing it takes 27 ms over USB, or 30 ms over Wi-Fi 6 (Quest 3 at 90 Hz, Windows,
  RX 6800, 160 Mbit/s).
- **Sharp.** The headset sharpens the picture itself, at no cost to the PC or the stream.
- **Windows and Linux.** Both are equal targets.
- **Cable or Wi-Fi.** USB streaming without ADB, or 5 and 6 GHz Wi-Fi with adaptive bitrate and
  error correction.
- **Open source.** A new codebase, not derived from any other streamer.

<details>
<summary><b>Why not one of the others?</b></summary>

<br>

- **Oculus (Meta Quest) Link** has the worst encoding performance your GPU will ever see.
- **Steam Link** is closed source and pretty broken, with issues that have existed since forever.
- **Virtual Desktop** is Windows-only and predicts controllers on the headset, which is bad for
  Beat Saber.
- **ALVR** works situationally and it's just a pain to deal with.

</details>

## Getting started

### What you need

| | Requirement |
|---|---|
| **Headset** | Meta Quest 2, 3 or 3S |
| **Windows** | Windows 10 or 11 (64-bit), AMD or NVIDIA GPU with an up-to-date driver |
| **Linux** | AMD RX 6000 or newer (Mesa RADV) or NVIDIA (proprietary driver), and PipeWire |
| **Software** | Steam with SteamVR installed |
| **Connection** | A USB 3 cable, or 5/6 GHz Wi-Fi with the PC on Ethernet |

Intel GPUs are not tested yet.

### 1. Set up the PC

1. Download the archive for your system from the
   [latest release](https://github.com/RyleeeeeUwU/openlink/releases/latest) and unpack it where it
   can stay: SteamVR loads the driver from inside that folder.
2. Close SteamVR and start `openlink.exe` (Windows) or `./openlink` (Linux). If Windows Firewall
   asks, allow **private and public** networks: Windows treats the USB cable as a public one.
3. Open the **Setup** page and press the button next to anything that is marked.

### 2. Set up the headset

1. In the headset's own browser, open the
   [latest release](https://github.com/RyleeeeeUwU/openlink/releases/latest), download the `.apk`
   and install it from the browser's downloads. This needs no developer mode and no PC.
2. Find OpenLink in the library under **Unknown sources**, and allow the microphone when asked.

<details>
<summary><b>The headset will not install it? Use developer mode</b></summary>

<br>

1. In the Meta Horizon phone app, turn on **Menu > Devices > your headset > Headset settings >
   Developer mode**.
2. Install the `.apk` from the PC with SideQuest, the Meta Quest Developer Hub or
   `adb install -r <file>.apk`.

</details>

### 3. Play

1. Start OpenLink on the PC.
2. Plug the headset in and start OpenLink on it. Allow the USB network when it asks; it finds the
   PC by itself.
3. Start SteamVR from Steam, then a game.

For Wi-Fi, pick it on the **Connection** page and save. The [guide](docs/GUIDE.md) covers
resolution, sharpening, connections, bitrate and controller prediction in detail.

<table>
  <tr>
    <td width="50%"><img src="docs/images/app-connection.png" alt="The Connection page: USB cable or Wi-Fi"></td>
    <td width="50%"><img src="docs/images/app-tracking.png" alt="The Tracking page: Oculus Link or Precise controller prediction"></td>
  </tr>
  <tr>
    <td align="center">Pick the cable or Wi-Fi</td>
    <td align="center">Pick how controllers are predicted</td>
  </tr>
</table>

## Troubleshooting

<details>
<summary><b>The headset does not connect over USB</b></summary>

<br>

- Check that **USB cable** is selected on the Connection page, and that you allowed the USB network
  on the headset.
- **Windows:** the firewall is the usual reason, above all if Wi-Fi works and the cable does not. See
  [Windows Firewall blocks the USB cable](#windows-firewall-blocks-the-usb-cable).
- **Running a VPN?** It can block the headset, even over the cable. The Home page says when it finds
  one, with a button to fix it for NordVPN and Mullvad. For others, disconnect the VPN and quit its app,
  or allow local network (LAN) access in its settings.
- **Windows 10** may lack the driver for the headset's USB network link. Use the ADB fallback
  below, or Wi-Fi.
- **Headset in developer mode?** Tick **ADB fallback** on the Connection page. It needs USB
  debugging allowed on the headset and `adb` on the PC.

</details>

<details id="windows-firewall-blocks-the-usb-cable">
<summary><b>Windows Firewall blocks the USB cable</b></summary>

<br>

Windows treats the USB cable as a **public** network, so allowing OpenLink on private networks only
lets Wi-Fi through. OpenLink notices: press **Allow** on its Home or Setup page and confirm the
administrator prompt. It opens OpenLink's port to the cable and your local network only, and switches
off rules that block OpenLink.

**Without the button**, one command does the same for the cable:

1. Open the Start menu, type `powershell`, right-click **Windows PowerShell** and pick **Run as
   administrator**.
2. Paste this and press Enter. It opens OpenLink's port to the cable only:

   ```powershell
   netsh advfirewall firewall add rule name="OpenLink USB cable" dir=in action=allow protocol=UDP localport=9757 remoteip=fe80::/10 profile=any
   ```

3. Restart the OpenLink app on the headset.

**Without the command line:** open the Start menu, search for **Allow an app through Windows
Firewall** and press **Change settings**. Tick **openlink** and both its **Private** and **Public**
boxes. If it is not listed, add `openlink.exe` with **Allow another app**.

**Still blocked?**

- Windows adds rules that block OpenLink if its firewall question was cancelled, and those win over
  any that allow. Press Win+R, run `wf.msc`, open **Inbound Rules**, and disable every **openlink**
  rule with a red blocked sign.
- In **Windows Security > Firewall & network protection > Public network**, untick **Blocks all
  incoming connections**.

To undo it, delete the rule in `wf.msc` > **Inbound Rules**: **OpenLink headset** is the button's,
**OpenLink USB cable** the command's.

</details>

<details>
<summary><b>The USB connection drops often (Linux)</b></summary>

<br>

Set the cable's connection to IPv6 only in NetworkManager:

1. Connect the Quest in USB cable mode and make sure audio and video come through.
2. Open NetworkManager's connection settings and find the wired connection for the Quest (it
   should report a speed of 3.75 Gbit/s).
3. Set IPv4 to **Disabled**.
4. Set IPv6 to **Link-Local** and enable **IPv6 is required for this connection**.
5. Disconnect that wired connection, then connect it again.

</details>

<details>
<summary><b>The headset does not connect over Wi-Fi</b></summary>

<br>

- Pick **Wi-Fi** on the Connection page and save. In USB cable mode, headsets on Wi-Fi are ignored.
- The PC and the headset have to be on the same network.
- **Windows:** if the Home page says that Windows Firewall keeps the headset out, press **Allow**.
- **Running a VPN?** The Home page says when it finds one, with a button to fix it for NordVPN and
  Mullvad. For others, disconnect the VPN and quit its app, or allow local network (LAN) access in its
  settings.
- Just switched modes? Restart the app on the headset, or give it 15 seconds to look again.

</details>

<details>
<summary><b>Your voice sounds slow and deep (Windows)</b></summary>

<br>

The headset's microphone goes through **Steam Streaming Microphone**, whose playback and recording
side have to be set to the same format, with 2 channels. OpenLink sets both when they are not. If its
Home page says that it could not, or the microphone was already in use by another app:

1. Press Win+R and run `mmsys.cpl`.
2. On the **Playback** tab, double-click **Steam Streaming Microphone**, open **Advanced** and pick a
   **2 channel, 16 bit, 48000 Hz** format.
3. Do the same on the **Recording** tab, with exactly the same format: the bit depth matters, too.
4. Restart the apps that use the microphone.

If the device is there twice (one is called "2- Steam Streaming Microphone"), close SteamVR and press
**Remove duplicates** on OpenLink's Setup page first.

</details>

<details>
<summary><b>The picture stutters or shows artifacts</b></summary>

<br>

- **Wi-Fi:** connect the PC to the router by Ethernet, use 5 or 6 GHz, and stay in the same room as
  the access point.
- **USB:** use a USB 3 cable and port. USB 2 tops out well below the default 200 Mbps.
- Lower **Maximum bitrate** on the Video page to about 150 Mbps, then raise it while the stream
  stays clean. **Statistics** shows where it is holding.

</details>

<details>
<summary><b>It stopped working after an update, or after moving the folder</b></summary>

<br>

The desktop app, the SteamVR driver and the headset app must come from the same release: 0.3.1 does
not work with the driver or the headset app of 0.3.0. To update all three:

1. Quit OpenLink from its tray icon and close SteamVR.
2. Unpack the new release where it can stay, start OpenLink from there and install the driver again
   on the **Setup** page.
3. Install the new APK on the headset, over the old one.

Moving the folder also means installing the driver again.

</details>

<details>
<summary><b>SteamVR turned the driver off after a crash</b></summary>

<br>

In SteamVR, open **Settings > Startup / Shutdown > Manage Add-Ons**, turn **openlink** on and restart
SteamVR.

</details>

<details>
<summary><b>The SteamVR dashboard is invisible (Linux laptops with two GPUs)</b></summary>

<br>

Steam has to run on the same GPU OpenLink streams from. The desktop app's Home page detects this
and says how to start Steam on the right one.

</details>

<details>
<summary><b>Controllers overshoot</b></summary>

<br>

Try **Precise** on the Tracking page. It applies at once, even in a game.

</details>

<details>
<summary><b>I closed the window and OpenLink is still running</b></summary>

<br>

It stays in the system tray. Click the icon to open the window again, or right-click it and pick
**Quit OpenLink**. GNOME needs the AppIndicator extension to show it; on a desktop without a tray,
closing the window quits OpenLink.

</details>

### Reporting a problem

1. Press **Gather logs** in the desktop app.
2. Make the problem happen, then press **Stop gathering**.
3. [Open an issue](https://github.com/RyleeeeeUwU/openlink/issues) that says what happened.

The logs land in `Downloads/openlink-logs-<date>.zip`.

> [!WARNING]
> The zip can contain your user, computer and network names and your Steam account name.

## Status

OpenLink is in **open beta** and perfectly functional. This is where each feature stands on the
road to 1.0.0.

✅ Done · 🧪 Experimental · 🟡 Partial · ❌ Not working yet

| Feature | Windows | Linux |
|---|:---:|:---:|
| **Streaming** | | |
| Video and audio | ✅ | ✅ |
| Wi-Fi | ✅ | ✅ |
| USB cable | ✅ | ✅ |
| PC hotspot | 🧪 | ❌ |
| AMD and NVIDIA GPUs | ✅ | ✅ |
| Sharpening | ✅ | ✅ |
| Motion smoothing | 🧪 | 🧪 |
| **SteamVR** | | |
| Dashboard and overlays | ✅ | ✅ |
| Throttling behavior | ✅ | ✅ |
| Boundary and floor | ✅ | ✅ |
| Battery status | ✅ | ✅ |
| Correct headset model | ✅ | ✅ |
| Live refresh rate switching | ✅ | ✅ |
| **Apps** | | |
| Desktop app with guided setup | ✅ | ✅ |
| Runs in the background | ✅ | ✅ |
| Statistics and log gathering | ✅ | ✅ |
| Headset app interface | 🟡 | 🟡 |

The headset app only shows simple status text for now. **After 1.0.0:** H.264 and AV1 encoding, and
automatic detection of the refresh rates and resolutions a headset supports. A Steam Frame or Pico
client is not planned.

## Building from source

You need Rust, and a GPU with Vulkan Video H.265 encoding to stream. The server also needs PipeWire
headers and clang on Linux, or the MSVC toolchain and the Vulkan SDK on Windows. The Quest app needs
the Android SDK and NDK.

| | Linux | Windows |
|---|---|---|
| **Install the driver** (SteamVR closed) | `scripts/install-driver.sh` | `scripts\install-driver.ps1` |
| **Run the desktop app** | `cargo run --release -p openlink-server` | `cargo run --release -p openlink-server` |
| **Build and install the Quest app** | `scripts/build-quest.sh --install` | `scripts\build-quest.ps1 -Install` |

<details>
<summary><b>Repository layout</b></summary>

<br>

| Path | What it is |
|---|---|
| `crates/openlink-protocol` | Wire protocol and clock sync |
| `crates/openlink-tracking` | Pose math and prediction policy |
| `crates/openlink-driver` | SteamVR driver (pure Rust) |
| `crates/openlink-server` | Desktop app `openlink` (GUI and session) |
| `crates/openlink-client` | Headset client core and `mock-headset` |
| `crates/openlink-quest` | Quest app (OpenXR, NativeActivity) |
| `driver/openlink` | SteamVR driver manifest and resources |
| `scripts` | Build, install and packaging scripts |

</details>

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how it works and why.

## License

[GPL-3.0-only](LICENSE)
