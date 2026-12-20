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
- PC and headset on the same network: PC on Ethernet, headset on 5 or 6 GHz Wi-Fi is best.
  Or a USB cable ("USB cable" in the app).

On the PC, once
---------------
1. Unpack this folder where it can stay: SteamVR loads the driver from inside it.
2. Close SteamVR, start ./openlink and press "Install" next to the driver on its Setup page
   (older ones are removed), or run:   ./install-driver.sh
   If you move the folder later, do it again. To remove: ./install-driver.sh --remove

Every time
----------
1. Start ./openlink (the desktop app).
2. Start the OpenLink app on the headset. It finds the PC by itself; the app shows "connected".
3. Start SteamVR from Steam, then a game.

On the headset, once
--------------------
Installing an app from outside the Meta store needs developer mode (Meta Horizon app on your
phone: Menu > Devices > your headset > Headset settings > Developer mode). Then install
openlink-quest.apk with SideQuest, the Meta Quest Developer Hub, or:
    adb install -r openlink-quest.apk
It appears in the headset's library under "Unknown sources". Allow the microphone when asked.

Reporting a problem
-------------------
In the desktop app, press "Gather logs", make the problem happen, then press "Stop
gathering". It packs everything we need into Downloads/openlink-logs-<date>.zip. Send us that file
with a few words on what happened. It can contain your user, computer and network names and
your Steam account name, so send it to the OpenLink developers only.

Notes
-----
- The desktop app, the driver and the headset app must come from the same release: after
  updating, install the driver again (Setup page or ./install-driver.sh) and reinstall the APK.
- Laptops with two GPUs: if SteamVR's dashboard is invisible, the desktop app says how to
  start Steam on the right GPU.
- Built on Arch Linux; it needs a recent glibc (see the version note in VERSION.txt).
