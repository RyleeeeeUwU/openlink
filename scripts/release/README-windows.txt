OpenLink beta for Windows
=========================

OpenLink streams SteamVR to a Meta Quest 2, 3 or 3S, which then works like a SteamVR headset.

Needs
-----
- Windows 10 or 11, 64-bit.
- An AMD or NVIDIA GPU with an up-to-date driver (Vulkan Video H.265 encoding; tested: AMD
  RX 6800, NVIDIA RTX 4060 with driver 596.49). Intel is not tested yet.
- Steam with SteamVR installed.
- The OpenLink app on the headset (openlink-quest.apk, see "On the headset" below).
- A USB 3 cable between PC and headset. Or both on the same network (PC on Ethernet, headset
  on 5 or 6 GHz Wi-Fi), or the PC's own hotspot: choose either on the app's Connection page.

On the PC, once
---------------
1. Unpack this folder where it can stay: SteamVR loads the driver from inside it.
2. Close SteamVR and start openlink.exe. If Windows Firewall asks, allow OpenLink on private
   and public networks: Windows treats the USB cable as a public one.
3. On its Setup page, press "Install" next to whatever is marked: the SteamVR driver (older
   ones are removed) and the audio devices. For the USB cable, also press "Allow" next to
   Windows Firewall if it is marked. The last two ask for administrator rights once each.
   If you move the folder later, do this again. install-driver.bat installs the driver without
   the app; install-driver.bat -Remove removes it.

Every time
----------
1. Start openlink.exe (the desktop app).
2. Plug the headset in and start the OpenLink app on it. It says that it is waiting for a
   connection, asks once to use the USB network, and finds the PC by itself.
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
gathering". It packs everything we need into Downloads\openlink-logs-<date>.zip. Send us that file
with a few words on what happened. It can contain your user, computer and network names and
your Steam account name, so send it to the OpenLink developers only.

Notes
-----
- Closing the window keeps OpenLink running in the system tray (next to the clock). Click its icon to
  open the window again; right-click it and pick "Quit OpenLink" to end it.
- USB does not connect? Look at "Windows Firewall" on the Setup page first. Windows 10 may
  also lack the driver for the headset's USB network link. If
  the headset is in developer mode, tick "ADB fallback" on the Connection page instead.
- Controllers overshoot too much for your taste? Try "Precise" on the Tracking page.
- The desktop app, the driver and the headset app must come from the same release: after
  updating, install the driver again on the Setup page and reinstall the APK.
