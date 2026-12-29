# OpenLink architecture

OpenLink streams SteamVR to standalone headsets (Quest 2/3/3S/Pro first) over Wi-Fi or USB.
The aim is a headset that behaves like a native SteamVR HMD:

- **Tracking** that feels like Link / Steam Link / Lighthouse: no overshooting "standalone-style"
  controller prediction.
- **Image quality and latency** at Virtual Desktop's level: zero-copy hardware encode with
  H.264, HEVC and AV1 on NVIDIA, AMD and Intel.
- **Windows and Linux** as equal targets: everything but texture sharing, sync, the
  driver link transport and audio devices is shared code.
- **Open source** (GPL-3.0). A new codebase, not derived from ALVR.

## Components

```
 Quest (Android, OpenXR)                PC
 ┌──────────────────────────┐          ┌────────────────────────────────┐        ┌──────────────────────────────┐
 │ openlink-client          │   UDP    │ openlink-server  (`openlink`)  │  UDP   │ openlink-driver              │
 │  tracking thread  ───────┼─────────►│  session: clock sync, relay ───┼───────►│  (driver_openlink.so/.dll    │
 │  (500 Hz, sample @ now)  │          │                                │loopback│   inside vrserver)           │
 │  clock-ping responder ◄──┼─────────►│  GUI (egui), settings          │◄───────┼─ heartbeats, haptics         │
 │  decoder + reprojection ◄┼──video───┤  encoder (Vulkan Video HEVC)  ◄┼─frames──┤  HMD + 2× oculus_touch       │
 └──────────────────────────┘          └────────────────────────────────┘        └──────────────────────────────┘
```

| Crate | What it is |
|---|---|
| `openlink-protocol` | Message types, datagram framing, PC monotonic clock, headset↔PC clock sync |
| `openlink-tracking` | Pose math and the prediction policy (headset sample → `DriverPose_t`) |
| `openlink-driver` | SteamVR driver in pure Rust (OpenVR C++ vtables written by hand, layout-tested) |
| `openlink-server` | Desktop app `openlink`: session, relay, settings, GUI, encoder, audio devices |
| `openlink-client` | Headset client core + `mock-headset` for testing the PC side without a headset |

The driver is deliberately thin. It runs inside `vrserver`, so a bug there takes SteamVR down,
and it has no network access to the headset. Everything with real failure modes (sockets to the
headset, encoder, UI) lives in the server process, which can restart without restarting SteamVR.

## Tracking and prediction: what decides whether swings feel right

### Why other streamers' controllers "flop"

A standalone OpenXR app calls `xrLocateSpace(…, predictedDisplayTime)`. The Quest runtime then
extrapolates controller poses to that time, which is tuned for about 15 ms ahead. Streamers that
reuse this model ask for a pose at "now + encode + network + decode + display", roughly 40–80 ms.
The runtime's extrapolator is not built for that range, so every fast swing overshoots and then
snaps back. That is the floppy-saber feel.

### What OpenLink does (the Lighthouse / Link model)

1. **Sample controllers at now, never predict them on the headset.** (The head is another matter,
   see 5.) A dedicated thread calls `xrLocateSpace` with `time = now` for both grips at 500 Hz. It sends pose, `XrSpaceVelocity` (linear and
   angular) and the sample timestamp.
2. **Put the sample on the PC timeline.** NTP-style ping/pong runs over the same socket. The
   estimator (`protocol::clock`) keeps the median offset of the lowest-RTT quarter of a sliding
   window. This makes it robust to Wi-Fi spikes, which are asymmetric. It steps during warm-up
   and only slews afterwards, so timestamps never jump mid-session.
3. **Let SteamVR predict.** The driver reports the measured state with
   `poseTimeOffset = sample_time − now` (negative: "this pose is N ms old"). SteamVR then predicts
   to its own photon time with its own model, exactly as it does for Index controllers. Poses go
   to `TrackedDevicePoseUpdated` from the link thread the moment they arrive, not on the next
   `RunFrame`.
   How far ahead that is, the game decides. Beat Saber (Unity, OpenXR, 90 Hz) moves its sabers by
   poses it asks for at the start of its update, 31 ms ahead; with the sample's own age that is
   almost three frame periods, and the photons come another 24-34 ms later on a Quest 3. (Seen with an
   OpenXR API layer. Unity asks again just before drawing, 22 ms ahead, but the sabers do not use
   that.) SteamVR covers its part in a straight line at the reported velocities.
   Link does the same, and OpenLink copies it. Beat Saber was recorded over Link for 14 minutes
   (Quest 3, 90 Hz), with an OpenXR API layer that asked Link's runtime for the controllers now
   and 10-80 ms ahead all the while. Every answer was the newest measurement carried on in a
   straight line at its own velocities (`q · exp(ω t)`, `p + v t`), exactly, at any speed and any
   distance. Nothing is shortened, damped or bent. Two numbers remain:
   - **How long.** The poses the sabers move by are carried on for 59 ms from the measurement (10th
     to 90th percentile 57.6-61.2). The velocities of a sample from the headset app belong to a
     moment 5 ms before it, from which its runtime had already carried the pose on, so the driver
     has SteamVR go 54 ms from the sample, by calling it older than it is (`poseTimeOffset`;
     `openlink-tracking`'s `SwingPredictor`). Never past the photons, which are nearer than that
     at 165 Hz.
   - **Which point goes straight.** While a controller turns, only one point of it can. Link's is
     5 cm from SteamVR's origin (`[0, −0.0196, −0.0460]` from the grip), which puts the controller
     some 30 mm elsewhere in a fast swing. The driver hands the pose over at that point and gives
     the way back to the origin in `vecDriverFromHeadTranslation`, which SteamVR applies after
     predicting.

   With both, SteamVR's answers for a replayed recording are Link's formula to 0.01° and 0.1 mm
   (median, over 10 rad/s). The pose and velocities SteamVR reports stay the measured ones, so
   throwing in games is not affected.
   Overshoot is part of this: it hides the latency, and Link's swings have it too. Everything
   cleverer felt wrong on a headset. Position and rotation each with its own acceleration made the
   centre of rotation flop about; a rigid body moved along its arc was floaty, shaky and hard to
   aim with; a line that got shorter with speed and braking drew full swings small and late; one
   that got longer while speeding up was "insanely wild". The first version (SteamVR's time and
   60% of the photon latency) had "perfect form", went slightly too far and grew with the latency.
   What a saber lags behind the hand is therefore the pipeline's own latency beyond those 59 ms.
   Prediction must not be stretched to hide that; the pipeline has to get shorter.
   This is the "Oculus Link" setting on the desktop app's Tracking page, and the default.
   The other one, "Precise", is that very predictor of the first 0.2.0, kept as it was
   (`openlink-tracking`'s `PreciseSwingPredictor`) for those who prefer controllers that barely
   overshoot to controllers that hide the latency. The driver runs only the chosen one,
   and a switch applies to the next sample.
   Judged on a headset, after the same recording had been made over OpenLink: "seems perfect now".
   The first of those (10 minutes, 90 Hz) had Link's straight line and point, but went on for
   57.5 ms instead of 59.3; with the ages of samples and velocities measured in it, the second
   (6 minutes) had 58.8 ms for the left hand and 59.3 for the right. From the game's question to
   the photons OpenLink took 67 ms, against the 52 ms Link reports. Link has not been recorded at
   other rates.

   The photon latency used follows a new value over a few seconds: on a tester's Quest 3 it jumped
   between 34 and 45 ms every few seconds (the display stage taking one more vsync), which would
   move a slowly moving controller back and forth.
4. **Stale data holds still.** If a sample is more than 100 ms old (a Wi-Fi stall), velocities
   are zeroed so SteamVR holds the pose instead of extrapolating it across the room.
5. **The head is predicted on the headset, and its error fixed there.** SteamVR gets the head
   practically without velocity (`HMD_VELOCITY_SCALE`), so it renders with the pose as sent: the
   Quest runtime's prediction for the moment the picture will be seen. Each frame carries the pose
   it was rendered with and the headset reprojects from that to the actual display pose (Link and
   VD do the same).
   - **Position goes all the way.** Without depth and motion vectors the Quest's reprojection only
     turns the picture. A head position that is off is seen as the floor and everything near moving
     along with the head. Until 0.3.0 position was predicted a quarter as far as orientation, and
     testers' logs show what that left: 5-13 mm in ordinary play (95th percentile of 5 s), up to 31.
     Simulated with noisy velocities at 45-60 ms, going all the way leaves a quarter to a third of
     that when swaying, nodding or dodging, for 0.3-0.4 mm more noise with the head still. Judged on
     a Quest 3 in Beat Saber, where the floor had moved with the head: fixed. (Not measured there
     yet.) Orientation stays 8 ms short, which reprojection makes up.
   - **How far that is** is measured, not tuned (`openlink-client`'s `HeadTiming`): the pose a
     picture comes back with tells which sample it was rendered from, so that sample's age when the
     picture is seen. The median of the last pictures is followed over a second. Up to 0.3.0 it was
     corrected every 5 s from how far turning heads were ahead of their pictures; after a loading
     game had doubled the latency for a moment, heads were predicted up to 28 ms too far.
   - The headset logs both every 5 s: "head samples seen after" and "head prediction lead" for
     turning (meant to be -8 ms) and moving (meant to be 0).

### Controllers are real `oculus_touch` devices

Controllers use `Prop_ControllerType = oculus_touch` and `{oculus}/input/touch_profile.json`,
with the Quest render models. Every game's shipped Touch bindings and grip offsets therefore
apply unchanged, which matters for Beat Saber's saber angle. Those offsets are relative to the
Touch **raw** pose. SteamVR's render models give the exact position of the OpenXR grip relative
to raw (the `openxr_grip` component: `[±0.007, −0.00183, 0.10195]`, rotated 20.6° about X,
identical for Quest 2, Touch Plus and Touch Pro). The driver converts with
`world_from_raw = world_from_grip · inverse(raw_from_grip)`. The lever arm is included in the
linear velocity (`v + ω × r`).

Names follow Meta's own driver (Link), which games look for: the HMD is tracking system
`oculus` (in that spelling, although SteamVR's settings then refuse motion smoothing; see
[Motion smoothing](#motion-smoothing-the-drivers-and-the-servers-job)), manufacturer `Oculus`, model `Miramar` for a Quest 2 (Link uses the code name) and the
runtime's system name otherwise ("Meta Quest 3"); controllers are "Meta Quest 3 (Left
Controller)" and so on, with the matching render model. Which controllers a hand holds comes
from the OpenXR interaction profile: the app suggests its bindings for Touch, Touch Plus
(`XR_META_touch_controller_plus`) and Touch Pro (`XR_FB_touch_controller_pro`), so the runtime
binds the real one, and the plain Touch profile falls back to the headset's own controllers.

A controller that is put down stops being reported by the Quest within about a second (its
OpenXR action goes inactive). Passing that on as disconnected made SteamVR show "controller not
detected" whenever a controller rested on a desk, so the driver keeps reporting it at its last
pose (`presence.rs`) and only disconnects the controllers with the headset. Standby is
SteamVR's own: it shows a device as standby when its orientation stays nearly constant and its
`/proximity` input is false. The controllers declare `Prop_ContainsProximitySensor_Bool` and
report `/proximity` false once they have neither moved (1 cm, 2°) nor been touched for 15 s.

### Play space: the Quest's floor and boundary, no SteamVR room setup

The Quest already knows the room: its boundary (guardian) and floor. Poses are sent in a
"play space" built on the headset (`quest/src/play_space.rs`): OpenXR's STAGE (the boundary's
floor) with LOCAL's position and heading (where the user last recentred). So the floor is
always the Quest's, and holding the Meta button turns and moves SteamVR's world exactly as it
does a standalone app's, without touching the floor height. STAGE alone kept the floor but
ignored recentring; LOCAL alone follows recentring but sits at eye height. The render loop
re-reads LOCAL in STAGE a few times a second (a recentre or a redrawn boundary moves it) and
publishes it with a generation number; the tracking thread rebuilds its space from it, so poses
and the pictures' layer are always in the same space.

SteamVR gets its whole chaperone setup from the driver (`driver/src/chaperone.rs`):
`Prop_DriverProvidedChaperoneJson_String` holds a `chaperone_info.vrchap` universe with the
standing zero pose at the tracking origin (SteamVR's floor is the headset's), the boundary's
rectangle as play area and collision bounds (`HeadsetMessage::PlayArea`, sent again when a
recentre moves it), and `Prop_DriverProvidedChaperoneVisibility_Bool` false hides SteamVR's own
chaperone, since the Quest draws its boundary itself. The universe ID changed from "OLNK" so a
room setup made in SteamVR for the old one cannot bring its own floor along. The last boundary
is cached for the next SteamVR start, before a headset connects.

## Video pipeline

| Stage | Windows | Linux |
|---|---|---|
| Frame capture | `IVRDriverDirectModeComponent` → D3D11 textures with legacy shared handles, created by the driver | `IVRDriverDirectModeComponent` → GBM dmabufs (compositor) or SteamVR-allocated images shared as dmabufs (applications; opaque Vulkan memory fds on NVIDIA) |
| Driver → server | loopback TCP (`video_ipc`); handles inside the messages; a shared `ID3D11Fence` per frame | abstract-namespace `SOCK_SEQPACKET`; fds as `SCM_RIGHTS`; implicit dmabuf fences where the driver has them, and SteamVR finishes its GPU work before `Present` |
| Import | D3D11 opens the textures and copies each frame into NT-handle textures Vulkan imports | Vulkan imports the fds directly |
| Colour convert | compute shader to NV12 (Vulkan) | same |
| Encode | Vulkan Video H.265, QP per frame chosen by the server; NVENC/AMF planned | Vulkan Video H.265, CBR (pipelined on AMD and NVIDIA); VA-API/NVENC planned |
| Transport | UDP, Reed-Solomon parity per 48 datagrams, adaptive bitrate; over USB from an AMD GPU, sent while still being encoded | the same, sent once encoded |
| Decode | `AMediaCodec` in low-latency mode on the Quest | same |
| Display | OpenXR swapchain plus reprojection with the render pose | same |

Encode must be zero-copy: the texture SteamVR hands the driver is encoded on the same GPU,
without a round trip through system memory.

**Resolution: the center of view is streamed 1:1.** The lens shows the center of view at
about 1.5x the panel's density, so SteamVR's 100% is the panel enlarged for the lens (as a
native headset's is) and the stream's full-resolution size is measured against it: at the
default 100% the center is encoded 1:1 with what SteamVR renders, and foveation squeezes the
periphery, where the lens spreads the panel's pixels out (default 25% band: 1746x1886 coded per
eye on a Quest 3, 6.6 MP for both eyes, about 7.8 ms to encode on an RX 6800; a 40% band's 8.9 MP
took 10.2 ms and skipped frames at 90 Hz on Linux with RADV while encodes there were not pipelined). The stream used to be the panel's size everywhere
(SteamVR's 100% was that enlarged for the lens), which sent the center at 0.65x of what SteamVR
rendered there; the Quest compositor then spread each streamed pixel over ~1.5 panel pixels and
text looked soft next to other streamers. A dump of the stream (`--dump-video`) showed it crisp,
and a headset screenshot showed the same text 1.5x larger and blurred, so the loss was resolution,
not filtering: none of these made a visible difference, each measured in the headset: the
compositor's quality sharpening (halos around text), its normal sharpening, contrast-adaptive
sharpening on the PC, and a Catmull-Rom upscale to the lens's density on the Quest (+5.5 ms of
Quest GPU). Supersampling in SteamVR could not help either: whatever it renders is shrunk to the
stream's size. SteamVR's render size now depends only on the headset, so a resolution change
applies live.

**Sharpening** is the Quest compositor's own (`XR_FB_composition_layer_settings`), chosen on the
Video page like Link's in the Oculus Debug Tool: off, normal (the default) or quality. It reaches
the headset in `StreamConfig` and applies live; the PC does nothing for it, and the app's own frame
is the same either way. Normal is the default because it looks best with Link; quality drew halos
around text while the stream was panel-sized. For a while the eye images were drawn plainly, on the
grounds that a center at the lens's density needs no sharpening.
`debug.openlink.layer_filter` overrides the setting, for comparisons.

**Downscaling.** Outside the foveation band, and wherever SteamVR or a game supersamples, the
converter shrinks each eye. Each output pixel averages four bilinear taps spread over its
footprint, and in and around the foveation band subtracts four more taken further out, which is
what keeps the detail an average loses (`resample` in `rgba_to_nv12.comp`). Where the source is no
larger than the output it takes one bilinear tap, and where a pixel maps 1:1 onto a texel centre (the whole
foveation band when SteamVR renders at its 100%, which is exactly the stream's full-resolution
size: `HeadsetInfo::render_size` rounds to even sizes for this) it reads that texel alone, so the
center is an exact copy.

Without the outer taps, and with a single tap for sources up to 1.25x larger, 150% in SteamVR came
out softer than 100%. Shrunk to a Quest 2's 2464x2638, against FFmpeg's Lanczos (100%):

| Source | Edge strength, before | now | PSNR, before | now |
|---|---|---|---|---|
| 3016x3228 (SteamVR at 150%) | 78% | 100% | 35.8 dB | 41.9 dB |
| 5430x5812 (Beat Saber on top of that) | 82% | 97% | 38.4 dB | 40.5 dB |

The outer taps fade out where foveation squeezes 1.5 pixels into one, so they cost next to nothing:
0.29 instead of 0.27 ms for both eyes of the larger one with a 30% band on an RX 6800, 0.43 instead
of 0.39 with 60%, and 0.65 instead of 0.52 without foveation (`openlink --convert-selftest`, which
takes the band as an optional last argument). Lanczos-2 stretched over the footprint was used for a
while, but took 2.8 ms where four taps took 0.75.

**Windows capture.** The driver creates every swap texture (the compositor's and each
application's) as a D3D11 texture with `D3D11_RESOURCE_MISC_SHARED`, on the adapter it names in
`Prop_GraphicsAdapterLuid_Uint64` so SteamVR renders on the same GPU. On Windows a
`SharedTextureHandle_t` is that texture's legacy shared handle, which is global, so the server
opens the same textures by the handles the driver announces. Vulkan implementations do not
reliably import legacy handles, so the server's D3D11 device copies each frame into textures of
its own with NT handles, which Vulkan imports as `D3D11_TEXTURE` memory (measured on an RX 6800:
0.9 ms for copy and convert together, two 2628x2736 eyes). D3D11 has no implicit fences: in `Present`
the driver acquires the keyed mutex of SteamVR's sync texture (the compositor holds it until its
work is submitted) and signals a shared `ID3D11Fence` to the frame's id; the server duplicates
that fence out of vrserver (`DuplicateHandle`, so vrserver must not run elevated), its copy
waits for the value on the GPU, and Vulkan waits for the copy's own fence imported as a timeline
semaphore. Windows has no `SOCK_SEQPACKET`, so the link is loopback TCP with length-prefixed
messages and a writer thread whose bounded queue gives `try_send` the same never-block
behaviour.

**Linux GPU choice** (`openlink_protocol::gpu`). The driver allocates the compositor's
textures on one render node, SteamVR's compositor renders on a Vulkan device of its own choosing,
and the server encodes on a third choice; all three must be the same GPU. The driver used to
assume `/dev/dri/renderD128`, which on a laptop with an Intel iGPU and an NVIDIA dGPU is the
iGPU: it cannot encode H.265, and SteamVR's compositor, free to pick the NVIDIA GPU, imported the
iGPU's linear dmabufs there and hung in its first frames. Now the driver and the server both
enumerate the Vulkan devices that have a DRM render node and take the one that has
`VK_KHR_video_encode_h265`, a discrete one before an integrated one, then the one with the most
device-local memory (`OPENLINK_RENDER_NODE` overrides it). The driver steers SteamVR there with
`Prop_GraphicsAdapterLuid_Uint64`, as on Windows: on Linux the compositor compares it with the
first 8 bytes of each device's `VkPhysicalDeviceIDProperties::deviceUUID`, little-endian (its log
prints "HMD deviceUUID is ..." and "Found adapter LUID specified by HMD driver"). So no PRIME
offload variables are needed in SteamVR's launch options.

That covers the compositor, not the clients that draw SteamVR's dashboard and overlays: Steam's
`steamwebhelper` (the dashboard panel) and SteamVR's `vrwebhelper`s draw web pages with OpenGL,
and their OpenVR client copies each picture into a Vulkan image on a device of its own and
signals the compositor's shared semaphores. Left alone, both APIs end up on the GPU that drives
the desktop (Mesa's device-select layer lists it first), which on a laptop cannot import the
dGPU's semaphores: `vrclient_<process>.txt` logs `vkImportSemaphoreFdKHR failed with error -13`,
every `SetOverlayTexture` fails (`webhelper_vr.txt`), and the dashboard is invisible while the
laser still hits it. NVIDIA's PRIME offload variables alone (OpenGL on NVIDIA) change nothing;
moving only Vulkan (`MESA_VK_DEVICE_SELECT=10de:28a0!`) fails differently
(`CVRSharedGLTexture::Init - failed to create shared Vulkan image`: OpenGL and Vulkan must share
a GPU to share textures); both together make the dashboard render. These processes are not
vrserver's children (`steamwebhelper` is Steam's, and `vrdashboard`, which starts the
`vrwebhelper`s, comes with the SteamVR launch), so the driver cannot set their environment:
Steam has to be started with it, and SteamVR then from Steam. The desktop app watches those logs
for either failure from a running process and shows the command (`server/src/steamvr_gpu.rs`).

**NVIDIA's Linux driver** (620.73, RTX 4060 Laptop GPU) differs from RADV in what SteamVR hands
over:

- The compositor's own textures are the driver's GBM dmabufs (block-linear modifiers such as
  `0x300000000606014`) and import as on RADV. Applications' images, which SteamVR allocates
  (`NewSharedVulkanImage`), arrive as opaque Vulkan memory fds (the fd is `/dev/nvidiactl`, not a
  dmabuf), so `vkGetMemoryFdPropertiesKHR` and a dmabuf import fail. The server tells them apart
  by the fd's link in `/proc/self/fd`, imports the others as `OPAQUE_FD` with a dedicated
  allocation, and transfers them from `QUEUE_FAMILY_EXTERNAL` rather than `FOREIGN_EXT`.
- NVIDIA attaches no implicit fences to dmabufs (every compositor texture's write fence reads
  "already signalled"), and SteamVR passes a sync texture of 0 to `Present` on Linux, so there is
  nothing to wait on. None is needed: a probe that painted each texture magenta after the server
  had read it found no magenta in the next read of the same texture, in 1800 compositor frames
  and in an OpenXR application's frames. SteamVR waits for its own GPU work before it presents.
- Under a light load (SteamVR Home) the driver's power management held the GPU at about 1 GHz
  instead of its 1755 MHz video clock, so a foveated frame (3520x1888 coded) took 7.2 ms to
  encode, where Windows did a full-size one in 5.7 ms, plus 2-2.7 ms to convert: 10 ms in
  sequence fits a 90 Hz frame but not a 120 Hz one. Encodes are pipelined as on Windows
  (`Quirks::pipelined`): over USB to a Quest 3 at 120 Hz the server sent 119.7 fps and the
  headset showed 118.5 new pictures a second, none lost; at 90 Hz, 90 fps, nothing skipped.
  Present-to-photon was 27-30 ms with an OpenXR test scene and 36-39 ms with SteamVR Home at
  about 190 Mbit/s, where the Quest's decoder alone took 10 ms of it.
- The video engine's quirks are those of NVIDIA's Windows driver (below): 16x16 minimum coding
  blocks and LOW_LATENCY tuning, keyed on the vendor ID.

**A busy GPU is not a hung one.** The convert and encode share the GPU with the game, and
behind a game that loads it fully they wait their turn: a Quest 3 at 144 Hz on a laptop RTX
4060 took the 2 ms convert to 14 and then 37 ms, and one frame waited over a second. That used
to count as a lost device and switched video off until SteamVR restarted. Waits now log each
second and give up only after 5 s (`vk::GPU_STALL_LIMIT_NS`); a real hang ends sooner, as
Windows resets a GPU stuck for 2 s and Vulkan reports `ERROR_DEVICE_LOST`. Frames that arrive
meanwhile are skipped, not queued. To wait less, the server asks for high global priority on
its Vulkan queues (NVIDIA refuses it to a process that is not elevated, on Linux one without
`CAP_SYS_NICE`: `ERROR_NOT_PERMITTED`, and the queues stay at normal priority) and raises its D3D11 device's GPU
thread priority, which the copy runs on.

**Waiting for SteamVR is not converting.** A frame reaches the server when SteamVR presents
it, while the game may still be rendering it on the GPU. On Windows the server waits on the CPU
for the driver's frame fence before copying, and the statistics show that wait apart from the
convert: on a laptop RTX 4060 the convert took 1.7 ms (worst 3) while the wait averaged the
game's 3.4 ms GPU time with 15–30 ms spikes. Those spikes were the GPU held at 32 W by the
laptop's power mode, not the encoder.

**Pipelines are rebuilt while a game runs, so they must not leak.** Every object a failed
`Encoder::new`, `Converter::new` or `Pipeline::new` created is destroyed again (`vk::Undo`).
Before, each failure left an encoder session behind, until NVIDIA refused new ones
(`ERROR_TOO_MANY_OBJECTS`) and the video froze for good. A failed build is retried once a second,
and its frame is released to SteamVR either way.

**AMD's Windows Vulkan Video driver** (RX 6800, driver 32.0.21045) differs from RADV in ways
the encoder works around, all gated on AMD under Windows (`encode::Quirks`):

- A session reset submitted on its own leaves every later encode completing without output
  (the feedback query never becomes available), so the reset goes into the first frame's coding
  scope.
- CBR and VBR are accepted but the bitrate is ignored (byte-identical streams at 20 and 200
  Mbit/s). Its constant-QP mode works but encodes about three times slower (9.9 instead of
  3.3 ms for 2176x1152). So the encoder stays in CBR and the server picks each frame's QP from
  its size and a VBV-like budget (`SoftRateControl`), passing it as the layer's minimum and
  maximum QP, which the driver does honour. The QP floor is 10, so the bitrate asked for is
  spent: at 18 a Quest 3 stream used a quarter of 180 Mbit/s and looked softer than on Linux.
- It writes SAO syntax into every slice header even when the SPS has SAO off, so decoders
  misparsed every slice (FFmpeg: `alignment_bit_equal_to_one=0`; the Quest 3 rejected the IDR
  and showed nothing). The SPS enables SAO.
- Quality level 1 of its 4 is as fast as 0 and 0.35 dB better at the same bitrate; 2 and 3
  are 25% slower.
- A full-size Quest 3 frame (4160x2208) takes 10.3 ms whatever the QP, so with the convert
  (1-1.6 ms) one after the other a 90 Hz stream managed 82 fps. Encodes are pipelined
  (`Quirks::pipelined`): the next frame is converted into a second source image while the
  current one encodes, and a finisher thread sends each frame the moment its encode completes,
  so the overlap costs no latency (90 fps, nothing skipped). On Linux NVIDIA (above) and RADV
  pipeline too; RADV had encoded in sequence, and with a 40% foveation band (10.2 ms encode
  on an RX 6800) skipped frames at 90 Hz.

**Sending while encoding.** Over a USB cable a frame used to be encoded (9 ms on an RX 6800) and
only then sent, which the pacing ("Freezes over USB" below) spreads over another 4 ms. But AMD's
Windows driver writes the bitstream into our buffer front to back while it encodes: of a 3520x1888
frame the first percent is there after 1.5 ms, half after 5-6 ms and the last byte after 8.5, 0.4 ms
before the fence signals. So the finisher thread looks at the buffer about every half millisecond
(`Pending::finish_in_parts`) and hands what is new to the sender, and little is left to send when
the encode ends.

- *How far the encoder has got* shows in the buffer, which is zeroed before every encode: three
  zero bytes in a row cannot occur inside a NAL unit, so where they do, nothing has been written
  yet. The size in the driver's feedback query tells when the frame is complete.
- *Vulkan promises none of this* before the fence, so it is only done with drivers it was measured
  on (`Quirks::written_in_order`), and when the fence has signalled every frame is compared with
  what was sent of it. Should they differ, the encoder starts again with an IDR and frames are
  sent complete from then on. The bitstream is the same to the bit either way.
- *Not over Wi-Fi*, which gets a frame out in 1.5 ms anyway, and where many small parts would take
  more of the air than one burst.

Measured with Beat Saber in SteamVR and a simulated Quest 3 on the same PC (160 Mbit/s, 90 Hz,
210 KB a frame): frames were complete on the headset 4.0 ms earlier, and present-to-photon went from
35.1 to 31.3 ms once the headset had shifted the PC's vsync to match. Frame rate, frame sizes and
the game's GPU time stayed the same, and the server took 49% of one processor core instead of 42.
None of 44,000 frames differed from what had been sent of them. Over a real cable a Quest 3 then
received all of 22,700 frames (four minutes), with a present-to-photon of 31 ms.

**From the decoder to the display.** Of those 31 ms (Quest 3, 90 Hz, USB cable, 160 Mbit/s) 6.5 were
spent decoding, about 6 waiting for the app's next frame, and 19 from there to the photons. The
encoder and the network take next to nothing, as SteamVR hands a frame over before the vsync it is
for. What could go without a worse or less smooth picture:

- *Drawing.* The runtime wakes the app so that its GPU work ends about 15 ms before the photons,
  however long it takes, so a millisecond of drawing is a millisecond of latency. It took 3.6 ms, of
  which undoing the foveation in the fragment shader was 1.4 and converting the decoder's sRGB
  values to linear, only for the swapchain to convert them back, was 1. Now a mesh undoes the
  foveation: each axis is warped by itself, so a grid with its lines where `Foveation::lines` puts
  them follows the warp to 1/64 of a pixel. And the values are written as they come
  (`GL_EXT_sRGB_write_control`). 1.5 ms, and the headset's GPU is 24% busy instead of 43. The old
  and new drawing of the same pictures differ by rounding: at most 2 of 255 steps in the centre and
  7 at the edges (PSNR over 55 dB).
- *Handing over.* The decoder's output was looked for every millisecond. A thread of its own waits
  for it now, and a listener for the picture that follows.
- *The margin.* SteamVR's vsync is shifted so that pictures arrive shortly before the app looks for
  them. How shortly was fixed at 6 ms. Now it follows how punctual they are (`client/src/pacing.rs`,
  which runs and is tested without a headset): 99 in 100 come within 2 ms of their usual time over a
  cable, so they get 3 ms, and up to 6 if they need it. If they suddenly all come later (a song
  starts, whose pictures take longer to decode than the dark menu's), the vsync is shifted at once
  and not just at the next regular correction. The sign for that is that even the most punctual of
  the last twelve came short: when a busy PC delays half of the pictures for some seconds, shifting
  does not help.
- *The display's real rate.* The margin only holds if SteamVR's vsync is exactly as fast as the
  display, and a display is not exactly as fast as it claims: a Quest 2 runs at 79.8, 89.8 and
  119.7 Hz. The headset measures its period by counting display frames one by one
  (`pacing::DisplayPeriod`). It used to divide 3 s by the nominal period, which on a Quest 2 counted
  one period too many, so SteamVR ran at 80.13, 90.13 or 120.03 Hz. Pictures then drifted through
  the whole display frame every few seconds, faster than the phase corrections could follow, and a
  tester's headset repeated 16 of 600 refreshes in every 5 s at best, whatever the PC. A simulated
  one with 1.8 ms of jitter repeats as many, and none with the right period. A Quest 3's display is
  so close to its nominal rate that it never showed.
- *Waiting for a late one.* If the picture is not there when the app's frame starts, the app waits
  for it, up to 1.9 ms at 90 Hz, instead of showing the last one again. Of 940 frames that waited,
  up to 3.4 ms in a test, none missed the display: the compositor needs a frame 12.4 ms before the
  photons.
- *After a hiccup* the pictures that are now late are skipped at once. Showing each in turn left all
  that followed a frame (11 ms) late for a third of a second or more.

Measured with Beat Saber's menu, the head and hands moving as in a recorded song, and the old and
new app taking turns: present-to-photon went from 31.2 ms (three runs, 31.0-31.3) to 26.8 (five,
26.6-27.2), the pictures shown a frame late from 61 a minute to 9, the repeated ones from 18 to 11,
and no display frame was missed. Over Wi-Fi 6 it went from 35.1 to 29.9 ms (one run each). At 120 Hz
it was 26-28 ms instead of 32, except when the encoder, which needs 8.2 of the 8.3 ms a frame has
there, fell a frame behind for some seconds, with either app.

Picking the picture up later in every frame does not work: the runtime predicts display times from
when the app finishes, so a wait counted back from the predicted time feeds on itself, and past a
certain point the app fell to 10-20 fps. What is left is decoding, 4.7 ms and another 1.1 for every
100 KB, and the runtime's own 15 ms.

**NVIDIA's Vulkan Video driver** (Windows 596.49, RTX 4060 Laptop GPU) first encoded a
full-size 4128x2208 frame in 44 ms (22 fps live), while FFmpeg's `hevc_vulkan` on the same GPU
and source did the same frame in under 9 ms. The differences, also in `encode::Quirks`:

- Its encoder searches every coding block size the SPS allows, and 8x8 blocks over a
  9-megapixel frame were most of the time. The SPS's smallest coding block is 16x16 there (as
  FFmpeg's): 26 instead of 5.7 ms with the tuning below, for 0.02 dB PSNR.
- LOW_LATENCY tuning at quality level 0: 5.7 ms. ULTRA_LOW_LATENCY took 11 ms at level 0 and
  16 ms at level 1 (the level AMD uses), with 0.2 dB lower PSNR. Levels 0-2 are the same
  encoder under LOW_LATENCY, 3 and 4 take 12-14 ms for 0.04 dB. Every encode completes
  before the next is submitted, so the tuning adds no lookahead or delay.
- Its CBR holds the bitrate, so up to the driver's limit (below) it runs as plain CBR without
  `SoftRateControl`, SAO off and the reset submitted on its own, as on RADV. It requires the H.265 rate control layer struct
  chained to every layer, even with no QP limits (optional in the spec): without it CBR fails
  with `VK_ERROR_INITIALIZATION_FAILED` at `vkEndCommandBuffer`. It is chained everywhere.
- Its rate control takes at most 120 Mbit/s (`maxBitrate`; RTX 4080 SUPER, driver 610.88): a
  tester's 180-200 Mbit/s setting streamed at 116-120. Only the driver's rate control has that
  limit, so with a higher setting it is turned off and `SoftRateControl` gives each frame its
  QP (`Quirks::own_rate_above_max`). It is the bounded kind there: an IDR is kept to about two
  frames' worth, going by the last one, and the second frame in a row over twice the target is
  answered with the QP that fits it. If the first frame fails, the next pipeline is back on CBR
  at the limit. Not yet run on an NVIDIA GPU. On RADV with the limit faked, a detailed moving
  scene took 190 of 200 Mbit/s, 0.6 dB better than CBR at 120, at the same encode time. Simple
  scenes take less than asked for, as the QP stops at 10.
- Its encoder reads up to 512 bytes past the end of the quantization delta map (see foveated
  encoding below), though the driver asks for no more memory than the map takes. Where the map
  ended within 256 bytes of a page boundary with nothing mapped after it, the first frame at that
  size took the GPU device down (Linux 620.85, RTX 4060), at 36 of the 357 positions of the
  center resolution and foveation sliders. A tester's app on Windows (RTX 3070) ended as it
  switched to one of them, a 100% center with a 30% band: most likely the same. The map's memory
  is allocated 64 KiB larger (`QP_MAP_PADDING`), after which all 357 encode.

The GPU itself was not the limit: during the slow encodes it ran at its full video clock
(P3, 1755 MHz), on the discrete GPU, with the encoder busy most of each frame.

When measuring the encoder (`--encode-selftest`), nothing else may be streaming: encodes from
two processes share the video engine and each then takes about a frame's time.

AV1 encode is a hardware feature: RTX 40+, RX 7000+, Arc / Core Ultra. On older GPUs (e.g. an
RX 6800) the GUI offers H.264/HEVC only. No software can change that.

**Foveated encoding** (`openlink_protocol::foveation`). The converter can squeeze each eye's
edges before encoding, and a mesh on the Quest stretches them back when the picture is drawn into
the (full-size) eye swapchain. Each axis is warped separately: a band around the lens's optical
axis (where the FOV's tangents are 0, so off center on the Quest's asymmetric FOV) keeps one
encoded pixel per pixel, and beyond it the size of an encoded pixel grows linearly to about 4
pixels at the image edge, so resolution has no visible step at the band. The warp is defined in
whole pixels: the band starts on an even pixel in both the full and the encoded picture, and
each side's curve is fitted to its own (whole) full and encoded length, which keeps both
directions in closed form (a quadratic and its inverse). That alignment matters: a first version
kept the band in fractions of the image, so every encoded pixel sat a fraction of a pixel off
the displayed one, and the headset's bilinear sampling blended neighbours everywhere; the center
came out visibly softer than unfoveated at every setting. At a 50% band the Quest 3 encodes
1444x1546 per eye instead of 2064x2208, about half the pixels, so less encode time, and the
bitrate goes mostly to the center. Because the warp is separable, the full-resolution region is
a rectangle and the corners are squeezed on both axes.

On top of that, where the GPU has `VK_KHR_video_encode_quantization_map` (RADV does, with 64x64
R32_SINT texels that only a linear, host-written image accepts), the encoder gets a QP delta map
that is round rather than rectangular: 0 inside the largest circle around the optical axis that
fits in the band, rising smoothly (in tangent space, so by angle from the axis) to +8 QP at the
edge of the view (`Foveation::falloff`). CBR still holds the bitrate, so the bits the edges give
up go to the center: in `--encode-selftest` at 60 Mbit/s, +8 QP on one half cost that half
1.2 dB PSNR and gave the other 0.5 dB at the same size. At a bitrate the content does not need,
RADV pads with filler instead and the center gains nothing. Without the extension the encoder
logs it and encodes at uniform quality. The parameters ride in every frame's
`FrameInfo`, so a picture is always unwarped with what it was warped with; changing the band size
changes the coded size, so the server rebuilds its encoder (the first frame is an IDR) and the
headset its decoder, but SteamVR's render size does not depend on it, so SteamVR keeps running.

**Largest picture.** The highest settings ask for more than the headset can decode: 150% center
with an 85% band is 8660x4678 for both eyes, and a Quest 3's decoder takes at most 8192 pixels a
side and 138,240 16x16 blocks (8192x4320). It refused to start and the picture stayed gone, while
the server, which only knew its encoder's 8192x8192, shrank its own side without telling the
headset. `StreamSize` (protocol crate) now works the size out in one place for the encoder, the
decoder and the settings page: it lowers the center resolution to the first whole percent that
can be decoded, and works the foveation out again for it, so the band stays on whole pixels.
The page says when it does. The limits are the Quest 3's, applied to every headset.

**Wi-Fi power-save.** The Quest app holds a `WIFI_MODE_FULL_LOW_LATENCY` Wi-Fi lock
(`quest/src/wifi.rs`). Without one the headset's radio may sleep between beacons, and the
router then holds its packets and releases them in clumps: on a strong link (-36 dBm,
2.4 Gbit/s on 5 GHz) a Quest 3 showed only 46-72 of 90 pictures a second, even at 20 Mbit/s.
Several frames arrived at once, overflowed the 4-frame queue to the decoder (each overflow
waits for an IDR), and audio dropped out with them. With the lock: 89.4-90 pictures a second,
no overflows, no audio underruns. Whether power-save is on had depended on what else on the
headset held a lock, so streaming looked fine one day and broken the next.

### Motion smoothing: the driver's and the server's job

SteamVR's motion smoothing synthesizes frames only for headsets its own compositor drives. With
a driver in direct mode it offers the setting and hands the user's choice to the driver
(`VRCompositor_ReprojectionMotion_*` in `GetFrameTiming`'s flags); the rest was measured with
SteamVR 2.19.7, the mock headset at 90 Hz and a test application with a set frame time:

- **The setting** shows as not supported for a direct mode headset whose
  `Prop_TrackingSystemName_String` is exactly `oculus`, as ours is. Only the settings page
  (global and per application) checks that; the setting itself works. The headset was called
  `Oculus` for a while to get the switch back, but the name also reaches games: SteamVR's OpenXR
  runtime calls the system `SteamVR/OpenXR : <name>`. ScoreSaber's server recognised a Quest 3
  from `... : oculus` but showed `Unknown` for `... : Oculus`, although its mod sent the model
  (`Oculus:Meta Quest 3`) both times. So the desktop app's Video page has the switch. It is
  OpenLink's own setting and off by default, where SteamVR's is on by default: the driver gets it
  with the other settings (`ToDriver::Settings`, sent on every change and with each heartbeat)
  and, while it is off, treats SteamVR's flags as unset. Switching it on also sets SteamVR's,
  without which its flags never come (the driver does that, as an application may not write
  `steamvr` settings); switching it off leaves SteamVR's alone.
- **Pacing is not SteamVR's.** The throttle count the driver reports in `GetFrameTiming` is only
  recorded: a 5 ms game went on at 90 fps. But SteamVR gives the game its next poses once
  `PostPresent` returns, so the driver holds that (`hold_game`).
- **A missed vsync brings no present.** The compositor presents once per game frame (63 a second
  for a 15 ms game), so nothing asks for the frames in between. The driver's vsync thread sends
  the game's last frame again for them (`fill_vsync`).

`driver/src/smoothing.rs` decides: more than 9 of 45 vsyncs without a new picture put the game at
half rate, and it gets its full rate back once its frames take less than 80% of a vsync interval
for a second (up to 16 s if that turned out to be a mistake before). While it is held, the frame
in between is sent a whole vsync early; a vsync missed otherwise is only known once it is there,
and its frame goes out late. The 15 ms game ran at 45.0 fps with 90 fps streamed, half of them
synthesized and none skipped; the 5 ms one kept its 90 fps.

The server (`server/src/video/motion.rs`) recognises a repeated frame by its content number and
synthesizes one with compute shaders, on any vendor's GPU:

1. Each new game frame is kept as a luma pyramid, 768 pixels wide at most (0.15 ms).
2. For a repeat, 8x8 blocks of the newer are searched in the older, from the smallest level up,
   with the head's rotation between the two taken out: the headset reprojects rotation itself.
   Blocks are compared over 12 pixels; over their own 8, thin bars were torn apart.
3. A 3x3 vector median drops lone mismatches, and the motion is carried on to the missing
   frame's time. Where it arrives twice the faster thing is in front; where nothing arrives,
   background was revealed and takes the slowest motion nearby.
4. The converter reads the game's picture shifted by that. SteamVR's own layer is not shifted.

Convert and synthesis averaged 1.6 ms a frame on an RX 6800 (0.5 ms without). Against the frame
the game would have rendered (`--smooth-selftest`), a moving object came to 31.7 dB where
repeating the last frame gives 21.8, a pan to 36.4 (23.1); what is left is at the edges of
objects and in the background they reveal. The shaders compile on a thread of their own: AMD's
driver took 17 s for an earlier version of the search, which froze the stream.

## Error correction and adaptive bitrate

**Error correction.** A frame's datagrams (`protocol/src/video.rs`) form blocks of up to 48, each
with its parity: a systematic Reed-Solomon erasure code over GF(2^8) with a Cauchy
matrix (`protocol/src/fec.rs`), so any 48 datagrams of a block of 48 rebuild it. Without parity, one
lost datagram made the frame undecodable and every frame after it useless until an IDR, which
is several times a normal frame and so often lost too on the link that lost the first one.
The headset completes a block as soon as it has enough of its datagrams and ignores parity that
arrives after its frame is complete. Encoding is a few multiply-adds per byte from a
64 KB table; rebuilding is Gauss-Jordan on at most a 20x20 matrix and only runs on loss.

The data goes out in order, then all parity, and both are dealt out to the blocks in turn, so a
burst of lost datagrams is shared between them. Sent block after block, as at first, a burst of 4
in one block was beyond the 5% parity of a clean link (3 for 48), however little the rest of the
frame had lost. Dealing also makes the blocks equally large. While they were filled up one after the
other, a 207 KB frame's last had 6 datagrams and a single one of parity: in a simulation at 2% loss
one such frame in 170 could not be rebuilt, and none of 4300 with equal blocks.

How many blocks a frame has follows from its length, which is not known yet when it goes out while
it is being encoded. The receiver sorts what has arrived into blocks once the last data datagram or
the parity tells it the length.

**Freezes over USB.** In a 286 s log from a Quest 3 on the USB network link (160 Mbit/s, 90 Hz)
the picture froze for 4-8 frames about every 10 seconds. Losses came with large frames: 1 of
103 seconds whose largest frame was under 200 KB had one, against about a fifth of the others,
and at 120 Hz (smaller frames) there was one in 30 s. The network stage grew by 16-18 us per KB, so the
link drained at 450-490 Mbit/s while frames were sent at 1.2 Gbit/s: more than half of each
waited in some buffer on the way (which one is not known), and the IDR sent to end the freeze, 1.7 times a normal
frame, was itself lost about half the time. So over USB frames are paced at 450 Mbit/s
(`video::pacing_bps`), IDRs carry at least 25% parity, and where the server picks the QP itself
(`SoftRateControl`) they are encoded 3 QP coarser. Not yet confirmed on a headset.

**Adaptive bitrate** (`server/src/abr.rs`). Once a second, from the headset's counters: a
frame lost for good cuts the bitrate by a quarter; more than 3% of datagrams lost (even if all
were rebuilt) or the network stage's median rising 50% (at least 5 ms) over its lowest in the
last 20 seconds cuts it by a tenth, since Wi-Fi queues before it drops. After three clean
seconds it rises 5% a second, up to the bitrate setting, and never goes below a quarter of
it. The encoder applies a new bitrate with a rate control command in the next frame's coding
scope (`Encoder::set_bitrate`; with `SoftRateControl` as the QP's new target), so there is
no new session and no IDR. The parity follows the datagram loss, smoothed (up at once, down
slowly): 10% plus three times the loss, at most 40%, since losses come in bursts.

`mock-headset --video-loss PERCENT` throws away video datagrams at random. At 2% against a
150 Mbit/s setting: 85% of frames lost a datagram and were rebuilt, 6 of 3400 could not be,
and the bitrate settled between 75 and 120 Mbit/s.

## Setup checks

The desktop app's Setup page (`server/src/setup.rs`) looks every few seconds at what has to be
installed on the PC:

- **SteamVR**: the folder `openvrpaths.vrpath` names, else any Steam library, and only if its
  `vrpathreg` is there: the registration outlives an uninstall.
- **The driver**: the folders in `external_drivers` whose manifest is OpenLink's (or, for a folder
  that is gone, whose name is). It is compared with the driver that came with the app by a hash of the
  sources each was built from (`driver/build.rs`), since the version number does not change between
  beta builds and the same sources do not always give the same bytes. Installing registers the app's own driver (`driver/openlink` beside it in
  an archive; in a source tree `dist/openlink`, put together from the release build as
  `scripts/install-driver` does) and unregisters every other copy, because SteamVR loads only one
  of several and not necessarily the right one. It refuses while `vrserver` runs. `steamvr.vrsettings`
  tells whether SteamVR blocked the driver after a crash. While SteamVR runs, a driver of another
  `PROTOCOL_VERSION` shows by its heartbeats (`Status::driver_mismatch`).
- **Audio** (Windows): Steam's devices are listed *and* a playback stream opens on each output.

`VR_PATHREG_OVERRIDE` (OpenVR's own variable) points all of it at another `openvrpaths.vrpath`,
to try installing without touching the real one.

## Statistics

The desktop app's statistics window (`server/src/stats_window.rs`) shows each stage of the
stream from figures measured where that stage runs, gathered in `server/src/stats.rs`:

- **SteamVR and the game**: the driver sends `FromDriver::Stats` every second
  (`driver/src/stats.rs`): presents, new versus repeated pictures (a repeat means the game had
  no new frame), frames handed to the encoder, and SteamVR's own frame timing
  (`IVRServerDriverHost::GetFrameTimings`, 64 frames four times a second). The game's GPU time
  is its pre- and post-submit GPU time, its latency the time from `WaitGetPoses` to its frame
  being ready. SteamVR's dropped and mispresented counts are not used: with the driver's
  virtual vsync they exceeded the frames presented while the game delivered every frame.
- **Encoder**: the video thread's own timings, every second.
- **Network and headset**: the headset sends its cumulative video counters every second
  (`HeadsetMessage::VideoStats`); the session turns them into rates. Each `FrameDisplayed`
  splits present-to-photons into stages. The network's share is measured from the moment the
  sender starts putting the frame on the network (`HeadsetLink::note_sent`) to its arrival, or
  from the end of the encode if the frame goes out during it.
  Subtracting the encoder's average time from the first stage instead gave nonsense: a frame's
  `present_ns` is the vsync it is presented *for*, up to a frame after the present itself.

## Gathering logs

"Gather logs" (`server/src/logcapture/`) collects what is needed to debug a tester's machine
between two presses of the button, into a staging folder in the cache directory, zipped into
Downloads at the end. While it runs, `logbuf` copies OpenLink's log to a file (OpenLink's
`debug` lines included, whatever `RUST_LOG` says; other crates at `info`, as they are chatty
below), the status is written once a second, and crash dumps are copied as they appear (Steam
may upload and delete them). The headset sends its own log: testers rarely have developer
mode, so the server repeats `ServerMessage::LogCapture` every second and the Quest app runs
`logcat` itself (`quest/src/logcat.rs`; an app sees its own process's lines, which include the
OpenXR runtime's, the decoder's and AAudio's) and sends it back in `HeadsetMessage::Log`
pieces, numbered so lost datagrams show as gaps; it stops by itself five seconds after the
repeats stop. With `adb` and a headset on USB debugging, the whole device's `logcat` and some
`dumpsys` output are added. On stop: SteamVR's logs whole (they start over with each SteamVR
run, and how it started matters), Steam's from where they stood (they only grow), the journal
or event logs over the same time, settings, and a description of the machine from whatever
tools it has (missing ones are skipped). On Windows also the last week's crashes of OpenLink and
SteamVR and the graphics drivers' errors from the event log: testers start gathering after a
crash, and OpenLink's own log of it ended with the process. Closing the window mid-capture still
packs it.

## Audio

Both directions share the headset socket (`openlink_protocol::audio`): game audio stereo
server → headset, the microphone mono headset → server. Uncompressed s16 at 48 kHz in 5 ms
datagrams (1.5 and 0.8 Mbit/s, small next to the video), so neither side needs a codec. A
sequence number per stream lets the receiver fill a lost packet with silence and keep timing.

Each receiver has a `JitterBuffer`. It watches the lowest level it reaches over 2 s (the margin
it actually had against jitter) and steers that towards 10 ms by dropping or repeating single
frames, one per callback at most. That also follows the drift between the PC's and the
headset's audio clocks, which would otherwise slowly empty or overfill it. A big excess (a
burst, or a reader that paused) is dropped in one go.

| Side | Linux | Windows | Quest |
|---|---|---|---|
| Devices | PipeWire streams with `media.class` `Audio/Sink` and `Audio/Source` ("OpenLink"), created while a headset is connected | User mode cannot create endpoints, so Steam's signed virtual drivers are used: the GUI creates their root devices (`audio/install.rs`, elevated) from the driver store or, where Steam never staged its drivers there, from the signed copies its service unpacks to `Common Files\Steam\drivers`. They get the instance names Steam gives its own (`ROOT\SteamStreamingSpeakers\0000`); 0.3.0 named them `ROOT\MEDIA\…`, and a tester ended up with Steam's pair beside ours, so the installer also uninstalls extra copies and the Setup page reports them. WASAPI loopback-captures the default output device (followed when it changes), and the microphone is rendered into "Steam Streaming Microphone" (or a device named in the settings). The SteamVR driver names "Steam Streaming Speakers" and Steam Streaming Microphone's input as the HMD's audio devices (`Prop_Audio_Default*DeviceId_String`), so SteamVR makes them the defaults while it runs. Steam Streaming Microphone's input defaults to +30 dB, which hard-clipped the headset's voice; the server holds it at 0 dB or below. It does not seem to convert between its two ends' formats either: with its output at 32 bit and its input at 16 bit, or the input at one channel, a voice comes out slow and deep, so the server reads both ends' formats, logs them and sets both to 2 channels, 16 bit, 48000 Hz when they differ or have one channel (`audio/policy.rs`: Windows has no documented way, so this is the Sound settings' own IPolicyConfig interface), and warns where that fails | n/a |
| I/O | process callbacks feed `audio::Bridge` | a 2 ms polling loop (with `timeBeginPeriod(1)` while streaming) feeds the same `Bridge`; WASAPI converts to 48 kHz s16 | AAudio low-latency streams; mic with the voice-communication preset (echo cancellation) |

The devices follow the headset: they appear when it connects and the server's settings enable
them, and vanish when it leaves, so the desktop falls back to the previous device. The desktop
remembers the choice by node name. The headset opens its streams when `Welcome` asks for them,
and reopens them if Android closes them (headphones plugged in).

## Wired connection

The default connection. Two paths over the cable, tried in this order by the headset app before
LAN discovery; the second only works if the PC offers it, which takes the "ADB fallback" setting
(off by default: then the PC neither looks for `adb` nor listens for its tunnel). Both end
in a relay on the PC (`server/src/usb.rs`, only in "USB cable" mode) that forwards the headset's
datagrams into the session from a loopback UDP socket of its own, so the session sees a headset
at a loopback address and runs unchanged; in this mode it drops datagrams from anywhere else, so
the stream cannot fall back to Wi-Fi.

**USB network link (NCM), no developer mode.** Horizon OS lets an app request the cable as a
network (`ConnectivityManager.requestNetwork` for `TRANSPORT_USB` without the INTERNET and
TRUSTED capabilities, `quest/src/usb_net.rs`); the system asks the user once. The link is IPv6
link-local only. A native app cannot subclass `NetworkCallback`, so the request uses the plain
class and the network is found by polling `getAllNetworks()` for the USB transport; the process
is then bound to it (`android_setprocnetwork`) and unbound again if no server answers.

```
client ──IPv6 link-local UDP 9757 (NCM)── PC relay ──UDP loopback── session
```

- Discovery is `Hello` to the all-nodes group `ff02::1` on the link's interface
  (`client::discover_usb`); the relay answers from the PC's own link-local address, so the
  client then talks to it directly.
- The relay listens on IPv6 UDP 9757 (IPv6 only, so it can share the number with the session's
  IPv4 socket) and accepts link-local senders only, one loopback socket per sender. Windows
  delivers multicast only to sockets that joined the group on that interface, so the relay
  joins `ff02::1` on every connected IPv6 interface every 2 s, which picks up the headset's
  adapter when it appears. It does not tell a USB adapter from another link-local network, so
  "wired only" rests on the headset app using IPv6 only on the cable.

**VPNs** can drop the headset's discovery on the LAN and possibly on the cable, with filters that do
not show among Windows Firewall's rules, and the server cannot tell a dropped datagram from one
never sent. `server/src/vpn.rs` therefore looks for a VPN's network adapter (a tunnel, or a known
name) every 5 s, and the Home page warns of it while no headset is connected. NordVPN and Mullvad
have command-line tools that can let the local network in or disconnect; these run only when the
user presses the button, since the VPN may be protecting them and is only a suspect.

**Windows Firewall** (`server/src/firewall.rs`) can be read without special rights, so the setup check
tells whether its rules let in a headset on the cable (a public network to Windows) or on the network
in use. The "Allow" button adds one rule (this executable, UDP 9757, from the local subnet and
link-local addresses) and switches off rules blocking OpenLink. That needs administrator rights, so
it runs in a second, elevated copy of the executable (`elevate.rs`), as installing the audio devices
does. "Block all incoming connections" is left to the user.

**ADB, developer mode.** ADB forwards TCP only (`adb reverse`), so the datagrams are tunnelled
through TCP (`protocol::usb`):

```
client ──UDP loopback── headset relay ══TCP (adb reverse, port 9757)══ PC relay ──UDP loopback── session
```

- The PC renews `adb reverse tcp:9757 tcp:9757` on every connected device every 3 s while no
  tunnel is up. adbd accepts a connection on the headset even when nothing listens on the PC
  (and closes it straight after), so the tunnel only counts once the PC's 8-byte greeting
  arrives. The headset relay reconnects on its own; the server has the client say Hello again
  from the new address.
- Framing is `[length: u16 LE][datagram]`. The UDP-to-TCP direction gathers whatever datagrams
  are already queued (the rest of a video frame's burst) into one write. TCP's head-of-line
  blocking costs nothing on a lossless cable; throughput is ADB's.

`mock-headset --usb-network IFINDEX` stands in for the NCM path on any interface with an IPv6
link-local address (multicast loops back), and `mock-headset --usb` for the ADB path minus adb.

## The desktop app without its window

Closing the window does not end the server: it goes on in the system tray (`server/src/tray/`)
until "Quit OpenLink" is picked there. `gui::run` keeps one winit event loop for the life of the
process, with eframe's window on it or, between windows, a handler that only waits to be woken.
The window is destroyed rather than hidden, as Wayland cannot hide one, and so nothing is drawn
and its GPU memory is free while a game runs (some 60 MB less in all on Windows). What it showed (`App`: page,
unsaved edits) outlives it. The loop has to be served even without a window: Windows
programs that broadcast a message wait for every top-level window to answer.

- **Windows**: `Shell_NotifyIcon` on a thread with a hidden window of its own, added again when
  Explorer restarts (`TaskbarCreated`).
- **Linux**: a StatusNotifierItem over D-Bus (`ksni`, no GTK). GNOME has no tray without the
  AppIndicator extension; as long as nothing shows the icon, closing the window quits.
- **Started again** while it runs: the second process asks the first over loopback UDP 9761 to
  show its window, and ends.

## The headset app without a PC

`start_client` in `quest/src/app.rs` looks for a PC (USB network link, ADB tunnel, LAN), streams
with the one that answers and, once that has been silent for 15 s (`Client::give_up_after`),
drops everything the connection had and looks again, by every way there is. Until those 15 s are
over the last picture stays, as a short dropout should not throw the user out of the game. The
server is never silent while connected: it answers clock pings several times a second.

While there is no PC, `quest/src/status.rs` shows what the app is doing as a quad layer 2 m
ahead, which only follows the user after a clear turn or a few steps. The text is drawn once per
change by `android.graphics` through JNI. "Connecting over ..." stays for 1.5 s at least, or
until the first picture, or nobody could read it. From the first picture on the layer and its
swapchain are gone, and a streaming frame is submitted exactly as before.

## PC hotspot

The third connection mode makes the PC the access point (`server/src/hotspot/`): a network of
its own, "OpenLink streaming", on one of the PC's wireless cards, so the stream crosses a single
radio hop with no router and no other traffic on the channel. Nothing changes in the protocol
or the headset app: the headset joins the network from Horizon OS's Wi-Fi settings (once; it is
remembered) and finds the PC with the usual broadcast discovery. A native app could only join
it itself through `WifiNetworkSpecifier`, which needs the password on the headset first.

- **Windows**: the Mobile Hotspot (`NetworkOperatorTetheringManager`), which runs on Wi-Fi
  Direct, so the card's driver needs no "hosted network" support. A manager is made for a
  connection profile, the network it shares (Windows requires one); the card is chosen as the
  manager's target adapter. Windows 11 24H2's per-session configuration sets SSID, password,
  band, WPA2 (5 GHz, every Quest) or WPA3 (6 GHz, required there) and "tethering over station"
  without touching the user's saved hotspot settings; earlier versions overwrite those and
  restore them on stop. Windows hands out 192.168.137.0/24 by default; the server reads the
  network from the "Wi-Fi Direct Virtual Adapter" that comes up. Windows' no-clients timeout
  (5 minutes) is disabled while it runs.
- **Linux** (not working yet, so not offered: `hotspot::SUPPORTED` is false there, the option
  is hidden and a saved hotspot mode loads as the default one): a NetworkManager AP connection with
  `ipv4.method shared` (10.42.0.0/24 by default), created on start and deleted on stop.
  NetworkManager's band setting has no 6 GHz. The backend stays built so a hotspot left by an
  older version is still taken down at start.
- **Only the hotspot's headsets**: like USB mode, the session drops datagrams from other
  networks (loopback stays allowed for `mock-headset`), so a headset still on the home network
  does not quietly stream through the router.
- **Never left running**: the service stops the hotspot when the mode changes, when the app
  is quit (the service is dropped after the window and tray), and on Ctrl+C or SIGINT/SIGTERM (a console
  control handler on Windows, a signal handler on Linux). A marker file in the config dir holds
  what is needed to undo it (on older Windows, the replaced settings), so a crash's hotspot is
  stopped at the next start.

## Open questions

- **Angular velocity frame.** Resolved: **local**. The OpenVR headers do not say whether
  `DriverPose_t::vecAngularVelocity` is in world or local space. Reading SteamVR's own
  prediction back (`GetRawTrackedDevicePoses`) while `mock-headset --spin-tilted` spins the
  controllers showed it computes `q * exp(w dt)`: within 0.02 deg of the local reading, 37 deg
  from the world one after 100 ms at 6 rad/s. Sending world-space velocities made swings
  predicted about the wrong axis (a controller swung from its butt end flopped instead of
  rotating about the hand).
- **Frame capture on Linux.** Confirmed in testing on SteamVR 2.19 under Wayland: the current
  `IVRDisplayComponent` ("display on desktop") path fails with `CHmdWindowSDL: VR requires direct
  mode` / `VRInitError_Compositor_CannotDRMLeaseDisplay`. vrserver and tracking work, but the
  compositor does not start, so Linux needs a direct mode driver before anything renders.
  Resolved: the HMD exposes `IVRDriverDirectModeComponent` on Linux and allocates swap textures
  with `IVRIPCResourceManagerClient::NewSharedVulkanImage`, and the compositor then runs at the
  headset refresh rate. That interface is only available once `vrcompositor` is up, after
  driver `Init`, so it is fetched lazily. Next step: import the textures into the encoder via
  `RefResource` + `ReceiveSharedFd`.
- **Compositor pacing in driver direct mode.** The driver sends a vsync event per headset frame
  (`DriverDirectModeSendsVsyncEvents`), but that only tells the compositor when vsync was; it
  does not make it wait. On an RX 6800 (Windows and Linux) the compositor presented once per
  vsync anyway. On an RTX 4060 Laptop GPU (NVIDIA 596.49, Windows) it presented about 232
  times a second, as fast as it rendered, so the server encoded about 190 fps and the Quest
  dropped all but 90 of them. The OpenVR header gives `PostPresent` to the driver "to take more
  time until vsync", so that is where the pacing belongs: once the driver sees more than one
  present per vsync interval ten intervals in a row, `PostPresent` blocks until the next vsync
  event (at most two periods). That latched within a second of startup, after which the
  compositor ran at 90 presents/s, the server at 89–90 fps with 0–1 skipped and the Quest at
  90 fps, 0 lost. A compositor that paces itself never trips the latch, so AMD is unchanged.
- **Display changes at runtime.** Resolved: they do not take. SteamVR reads the HMD's render
  target size and projection once, when the compositor starts; `SetRecommendedRenderTargetSize`
  and `SetDisplayProjectionRaw` later are accepted but the compositor keeps its swap textures
  and frustum (it stayed at the placeholder's 2876x3080 after a Quest 3 reported 1680x1760), so
  games render another FOV and aspect than the headset shows: severe distortion. The driver
  therefore saves the last headset's info (`last-headset.bin` in the platform config dir),
  describes that display from SteamVR's start, and asks SteamVR to restart
  (`IVRServerDriverHost::RequestRestart`) when a headset with a different size or FOV connects.
  The size the driver is given is the headset's panel size (looked up by model since OpenXR only
  reports the runtime's much smaller recommended size), enlarged for the lens. The lens
  concentrates the panel's pixels at the center of view, so a flat render target over the same
  FOV must be larger than the panel to match that density, which is why native headsets' 100% is
  above their panel size (Index: 1.4x). The matching size is the center pixels per radian times
  the FOV's tangent span; the lens profile is not queryable through OpenXR, so the center density
  comes from Meta's published PPD per model (`HeadsetInfo::render_size`; Quest 3: 25 PPD, 1.54x,
  3172x3428, rounded to even sizes; an unknown headset gets 1x). It does not depend on the
  stream's resolution, so only a different headset restarts SteamVR. The server re-checks the
  settings every 100 ms while a headset is connected and, when the stream changes, sends the
  headset a new `Welcome` (it rebuilds its swapchains and decoder).
- **Refresh rate at runtime.** Unlike the render size, the rate changes live. The HMD lists the
  headset's rates in `DisplayAvailableFrameRates` (with `DisplaySupportsMultipleFramerates` and
  `DisplaySupportsRuntimeFramerateChange`), which puts a refresh rate picker in SteamVR's video
  settings. Picking one saves `steamvr/preferredRefreshRate` and sends the driver
  `VREvent_SteamVRSectionSettingChanged`; SteamVR then sends
  `VREvent_Compositor_DisplayModeNotSupported` and (on Linux) asks for a restart, because it
  cannot switch a streamed display itself. The restart is not needed: the driver forwards the
  rate to the server (`FromDriver::RefreshRate`), which saves it as its own setting, and the
  usual settings path (polled every 100 ms) re-welcomes the headset and updates the encoder
  and the driver's `DisplayFrequency`. The driver then writes the rate back to
  `preferredRefreshRate`, so a rate picked in the desktop app shows in SteamVR too; the
  settings event that write causes finds the rate already applied and is ignored. The vsync
  pacer drops its measured period on a change and paces at the nominal rate until the headset
  measures the new one. On the Quest, `xrRequestDisplayRefreshRateFB` returns success but is
  ignored before the session is focused, so the app asks again every second until the display
  reports the rate; and `debug.oculus.refreshRate` (set over adb or by Singularity), when
  nonzero, overrides every app's request, takes effect live, and only lets go once cleared and
  the app restarted.
- **Quest client toolchain.** The plan is `openxr` + `ndk` crates with `cargo-apk`/`xbuild`. The
  `TrackingSource` trait in `openlink-client` is the seam: the OpenXR implementation slots in
  where `mock-headset` is today.

## Roadmap

1. **Skeleton (done).** Protocol, clock sync, prediction policy, SteamVR driver registering an
   HMD and Touch controllers, server relay, GUI, mock headset.
2. **Tracking on a real Quest.** OpenXR client app that samples at 500 Hz, plus input and haptics.
   Settle the angular velocity question. Compare swing feel against Steam Link.
3. **Video on Linux (done).** Direct mode capture as dmabufs, Vulkan Video H.265, UDP video
   transport, decode and reprojection on the headset.
4. **Windows (done, Vulkan Video).** The same pipeline over D3D11 shared textures, WASAPI
   audio. Tested on a Quest 3 with AMD and NVIDIA GPUs, on Windows and Linux. Next: Intel,
   NVENC/AMF as alternatives.
5. **Quality.** FEC and adaptive bitrate (done), foveated encoding (done), USB as a network link or through adb (done),
   Quest Pro face/eye tracking, hand tracking with skeletal input.
