OpenLink beta for Linux
=======================

OpenLink streams SteamVR to a Meta Quest 2, 3 or 3S, which then works like a SteamVR headset.

Needs
-----
- A GPU whose Vulkan driver encodes H.265 (Vulkan Video): AMD RX 6000 or newer with Mesa's
  RADV, or NVIDIA with its proprietary driver (tested: 620.73). Intel is not tested yet.
- PipeWire (for the headset's speakers and microphone).
- Steam with SteamVR installed.
- The OpenLink app on the headset (openlink-quest.apk, see "On the headset" below).
- A USB 3 cable between PC and headset. Or both on the same network (PC on Ethernet, headset
  on 5 or 6 GHz Wi-Fi): choose "Wi-Fi" on the app's Connection page.

On the PC, once
---------------
1. Unpack this folder where it can stay: SteamVR loads the driver from inside it.
2. Close SteamVR, start ./openlink and press "Install" next to the driver on its Setup page
   (older ones are removed), or run:   ./install-driver.sh
   If you move the folder later, do it again. To remove: ./install-driver.sh --remove

Every time
----------
1. Start ./openlink (the desktop app).
2. Plug the headset in and start the OpenLink app on it. It says that it is waiting for a
   connection, asks once to use the USB network, and finds the PC by itself; the desktop app
   then shows "connected".
3. Start SteamVR from Steam, then a game.

On the headset, once
--------------------
Update the headset to the latest Horizon OS. In its own browser, open
    https://github.com/RyleeeeeUwU/openlink/releases/latest
download the .apk and install it from the browser's downloads. This needs no developer mode.
If the headset will not install it, turn on developer mode (Meta Horizon app on your phone:
Menu > Devices > your headset > Headset settings > Developer mode) and install the .apk from
the PC with SideQuest, the Meta Quest Developer Hub, or:
    adb install -r openlink-quest.apk
It appears in the headset's library under "Unknown sources". Allow the microphone when asked.

Troubleshooting
---------------
USB cable mode disconnects often:
1. Connect the Quest in USB cable mode and make sure the audio and video are coming through.
2. Open NetworkManager's connection settings and find the wired connection for the Quest
   (it should report a speed of 3.75 Gbit/s).
3. Set IPv4 to "Disabled".
4. Set IPv6 to "Link-Local" and enable "IPv6 is required for this connection".
5. Right-click the wired connection, disconnect it, then connect it again.

The headset does not connect and you run a VPN: it can block the headset, even over the cable.
The app's Home page says when it finds one, with a button to fix it for NordVPN and Mullvad. For
others, disconnect the VPN, or allow local network (LAN) access in its settings.

Reporting a problem
-------------------
In the desktop app, press "Gather logs", make the problem happen, then press "Stop
gathering". It packs everything we need into Downloads/openlink-logs-<date>.zip. Send us that file
with a few words on what happened. It can contain your user, computer and network names and
your Steam account name, so send it to the OpenLink developers only.

Notes
-----
- Closing the window keeps OpenLink running in the system tray. Click its icon to
  open the window again; right-click it and pick "Quit OpenLink" to end it.
  GNOME needs the AppIndicator extension for that; on a desktop without a tray, closing the
  window quits OpenLink.
- USB does not connect, and the headset is in developer mode? Tick "ADB fallback" on the
  Connection page.
- Controllers overshoot too much for your taste? Try "Precise" on the Tracking page.
- The desktop app, the driver and the headset app must come from the same release: after
  updating, install the driver again (Setup page or ./install-driver.sh) and reinstall the APK.
- Laptops with two GPUs: if SteamVR's dashboard is invisible, the desktop app says how to
  start Steam on the right GPU.
- Built on Arch Linux; it needs a recent glibc (see the version note in VERSION.txt).
