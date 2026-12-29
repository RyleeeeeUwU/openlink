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
   ones are removed) and the audio devices (asks for administrator rights once).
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
Wi-Fi works but the USB cable does not connect: Windows Firewall treats the cable as a public
network and may keep the headset out. Press "Allow" on OpenLink's Home or Setup page and confirm the
administrator prompt. Without the button:
1. Open the Start menu, type "powershell", right-click Windows PowerShell and pick "Run as
   administrator".
2. Paste this as one line and press Enter (it opens OpenLink's port to the cable only):
netsh advfirewall firewall add rule name="OpenLink USB cable" dir=in action=allow protocol=UDP localport=9757 remoteip=fe80::/10 profile=any
3. Restart the OpenLink app on the headset.
Without the command line: open "Allow an app through Windows Firewall" from the Start menu,
press "Change settings" and tick openlink with both "Private" and "Public". If it is not
listed, add openlink.exe with "Allow another app".
Still blocked?
- Press Win+R, run wf.msc, open "Inbound Rules" and disable every openlink rule with a red
  blocked sign: Windows adds those if its firewall question was cancelled, and they win over
  any that allow.
- In Windows Security > Firewall & network protection > Public network, untick "Blocks all
  incoming connections".

The headset does not connect and you run a VPN: it can block the headset, even over the cable.
The app's Home page says when it finds one, with a button to fix it for NordVPN and Mullvad. For
others, disconnect the VPN and quit its app, or allow local network (LAN) access in its settings.

Your voice sounds slow and deep: Steam Streaming Microphone, which carries it, has to be set to the
same format for playback and recording, with 2 channels. OpenLink sets both when they are not. If
its Home page says that it could not, or the microphone was already in use by another app:
1. Press Win+R and run mmsys.cpl.
2. On the "Playback" tab, double-click Steam Streaming Microphone, open "Advanced" and pick a
   2 channel, 16 bit, 48000 Hz format.
3. Do the same on the "Recording" tab, with exactly the same format: the bit depth matters, too.
4. Restart the apps that use the microphone.
If the device is there twice (one is called "2- Steam Streaming Microphone"), close SteamVR and press
"Remove duplicates" on OpenLink's Setup page first.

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
- USB does not connect? See "Troubleshooting" above for Windows Firewall first. Windows 10 may
  also lack the driver for the headset's USB network link. If
  the headset is in developer mode, tick "ADB fallback" on the Connection page instead.
- Controllers overshoot too much for your taste? Try "Precise" on the Tracking page.
- The desktop app, the driver and the headset app must come from the same release: after
  updating, install the driver again on the Setup page and reinstall the APK.
