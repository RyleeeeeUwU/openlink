# OpenLink guide

The details behind the desktop app's settings. To install OpenLink or fix a problem, start with the
[README](../README.md).

- [Resolution and sharpening](#resolution-and-sharpening)
- [USB cable and Wi-Fi](#usb-cable-and-wi-fi)
- [PC hotspot](#pc-hotspot-experimental)
- [Controller prediction](#controller-prediction)
- [What "Gather logs" collects](#what-gather-logs-collects)

## Resolution and sharpening

- **SteamVR's render resolution** sets what the PC renders; **Center resolution** on the Video page
  sets what is streamed. At 100% and 100% the middle of the picture is sent pixel for pixel. A higher
  resolution in SteamVR alone gives smoother edges and less shimmer, but not more detail.
- **For more detail, raise both.** SteamVR's percentage counts all pixels and Center resolution counts
  each side, so 120% here goes with 144% there. It takes more encoding and more bitrate.
- **Sharpening** (Video page) makes edges and text crisper: Off, Normal (the default) or Quality,
  the choices the Oculus Debug Tool has for Link. The headset does it, so it does not slow the PC or
  the stream. Quality is stronger and can draw halos around text.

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
  press **Allow** on the Home or Setup page, or see
  [the README](../README.md#windows-firewall-blocks-the-usb-cable).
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
- A VPN on the PC can block the headset in either mode. While no headset is connected, the Home page
  says when one is running. For NordVPN and Mullvad it has a button that lets the local network in, or
  on Windows disconnects NordVPN; OpenLink never does that unasked. Mesh networks such as Tailscale are not reported, nor are VPN
  connections made with Windows' own settings.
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

## What "Gather logs" collects

Press **Gather logs** in the desktop app, make the problem happen, then press
**Stop gathering**. Everything from in between is packed into
`Downloads/openlink-logs-<date>.zip`: OpenLink's log (at debug level), its status once a
second, SteamVR's and Steam's logs, the headset's log (sent over the stream; no developer mode
needed, and with `adb` the whole headset's log too), crash dumps, system logs (on Windows also the
last week's crashes of OpenLink and SteamVR, so gathering after a crash helps too), and a description
of the PC (GPUs and drivers, audio, network and Wi-Fi, processes). It can contain user,
computer and network names and the Steam account name, so send it to the developers only.
Without a window: `openlink --headless --gather-logs SECONDS`.
