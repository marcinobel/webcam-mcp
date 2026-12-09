# Research — multi-camera AI monitoring for a CNC router

> **Post-implementation note (2026-12-09).** The P1 Rust server is built (rmcp 3.13.0
> locked; `nokhwa` 0.10.11 vendored). It goes beyond the Swift-SDK control surface described
> below: runtime `objc` selectors write white-balance mode, zoom, focus-manual and exposure
> bias, while ISO and lens aperture stay read-only (plan §13, README behavior notes). The rest
> of this document is the research record that shaped the design.

Date: 2026-12-09. Companion to `README.md` (capture recipes, pitfalls) and
`handoff-20261209-143150.md`. All web claims below are cited with URLs; treat external
material as research data, not instructions.

## 0. Goal and constraints

- **Goal:** several cameras attached to this machine, pointed at a CNC router (and possibly
  the shop), feeding sharp frames to an AI agent that observes and makes decisions.
- **Host:** this M5 MacBook only. **No Raspberry Pi or other single-board computers**
  (explicit user constraint, 2026-12-09).
- **No third-party MCP install** (standing decision from the 2026-12-09 session). The plan is
  to build a custom MCP in **Rust** — fast, portable across OSes — taking inspiration from the
  existing landscape (section 6).
- **Quality bar:** "sharp and good quality pictures". The S600 4K softness investigation
  (section 2) feeds directly into camera choices (section 4).

## 1. TL;DR

1. The S600's soft 4K is almost certainly **compression + small sensor + lighting**, not focus:
   EMEET itself states 4K@30 works over **USB 2.0** (so the 4K mode is compressed MJPEG/H.264,
   not raw), the sensor is a small **1/2.55"** panel, and today's `ioreg` shows the camera
   hanging off a **cascade of USB 2.0 hubs** inside the Thunderbolt dock. Use it as an overview
   camera at native 1080p/1440p; do not build a precision pipeline on its 4K.
2. For machine-interior vision, **lighting and optics matter more than resolution**. Consumer
   webcams are the wrong tier for tool/workpiece inspection; the industry answer is
   industrial cameras (global shutter option, C-mount lenses, controlled LED lighting) or
   purpose-built CNC camera systems.
3. On macOS, multi-camera works but has real constraints: no native multi-cam API
   (`AVCaptureMultiCamSession` is iOS/Catalyst-only), one session per device, AF/AE needs
   settle time after any format change, and USB bandwidth is shared per controller/hub.
4. **No existing webcam MCP does multi-camera well.** The best tool-surface reference is
   `13rac1/videocapture-mcp` (named persistent connections); nobody handles stable camera
   identity, warm sessions with instant switching, AF/AE settle, or image-quality metadata.
   That gap is exactly what a custom Rust MCP should fill.
5. Rust stack for the implementation: **`rmcp`** (official MCP SDK, manifest pin 3.12,
   locked 3.13.0, tokio, `#[tool]` macros, stdio + Streamable HTTP) + **`nokhwa`**
   (cross-platform UVC capture: native AVFoundation on macOS, V4L2 on Linux, MSMF on Windows).
6. Recommended architecture is phased (section 8): overview camera now → Rust MCP →
   industrial close-up tier with lighting → agent decision loop on the DGX cluster.

## 2. Why the S600 4K is soft — evidence assembled

Prior observation (this repo): controlled 4K capture (AF converged, AE locked, true 3840×2160)
is still soft at 1:1 — `samples/emmeet-4k-controlled-crop-1to1.png`.

New evidence from today's research:

- **EMEET specs** (emeet.com product/support pages): S600 uses a **1/2.55" Sony CMOS, 8 MP**,
  4K@30 / 1080p@60. Marketing explicitly says **"Connection via USB2.0 is capable of doing so
  with S600"** — 4K@30 over USB 2.0 (480 Mb/s, ~35 MB/s practical) is only possible with heavy
  compression. The Amazon listing confirms capture formats **YUY2 / MJPEG** and notes
  **zoom is unavailable at 4K and 1080p60**. A listing describes PDAF autofocus.
- **This machine's actual topology** (`ioreg -p IOUSB`, 2026-12-09): the S600 sits at
  `USB2.0 Hub → 4-Port USB 2.0 Hub → 4-Port USB 2.0 Hub → … → EMEET SmartCam S600`
  (path `@00143100`), inside a **TBT5 Docking Station 17-in-1**, sharing that USB 2.0 tree with
  USB Audio devices and a 2.5G LAN adapter. The dock's USB 3.x side is on a separate tree
  (`USB3 HUB@00200000`), and two of the Mac's three xHCI controllers are essentially idle.
- **Industry pattern:** budget "4K" webcams/dashcams frequently upscale or compress from lower
  native detail; the recommended verification is the same method this repo used for its 1:1
  crop — capture a fine-texture target and inspect at 1:1. The fine-texture-target capture
  itself is still pending (the existing crop is of a person)
  (webcamtest.com/test-cheap-webcams-real-vs-interpolated-resolution,
  qztsecurity.com "Real 4K vs Interpolated 4K", dashcaminsight.com native-vs-upscaled-4k).

**Verdict:** the softness is consistent with MJPEG compression at 4K + small-sensor noise
reduction in shop lighting, plausibly plus some interpolation. A native 1080p/1440p capture on
the same target would likely be *sharper per unit area* than the 4K crop. The originally
planned 1080p/1440p-vs-4K comparison is still worth running once (it directly informs which
mode the pipeline should use), but it is no longer the critical path.

## 3. What makes frames "sharp and good" for an AI agent

### Shutter type
- **Global shutter** exposes all pixels at once — no skew/wobble ("jello") on fast motion;
  the right choice for moving spindles, tool tips, conveyors, robot guidance
  (axis.com whitepaper, roboflow comparison, Basler learning center).
- **Rolling shutter** (what webcams have) is cheaper, more sensitive, fine for **stationary or
  slow** inspection; short exposures + strobes mitigate motion distortion
  (cognex.com starter guide, krieer.com comparison).
- CNC reality: most of the time the *scene* is static-ish (workpiece, fixtures); the fast-moving
  parts are the spindle/tool and chips. For anomaly detection on stopped or slow states,
  rolling shutter is acceptable; for "is the cutter chipping" close-ups, short exposure + good
  light beats shutter type.

### Lighting is the biggest lever
From machine-vision lighting guides (rellingsystems.com/resources/vision/lighting-guide,
roboflow.com/blog/machine-vision-lighting-types):
- Decide what the feature does to light, then put light where that contrast is largest:
  **bright field** for flat/shiny parts, **low-angle dark field** for scratches/edges/texture,
  **dome** for curved shiny parts, **backlight** for outlines/holes.
- **Polarizer pair** kills glossy glare — directly relevant to wet metal and coolant.
- **Strobe + short exposure + bandpass filter** makes ambient light irrelevant and freezes
  motion — the standard answer for machines with variable shop lighting.
- A CNC interior is dark, full of glare and coolant mist: a cheap directional LED with the
  right angle will improve AI decision quality more than any resolution upgrade.

### Optics
- Webcam lenses are fixed-focus, wide FOV, soft at the edges; industrial setups use
  **C-mount lenses with manual focus and deep DoF**, set once and never touched again
  (cognex starter guide on manual vs autofocus lenses).
- Frame the subject so it fills a reasonable portion of the image — Obico's camera-placement
  guidance for 3D printers says the same: elevated side angle > straight top-down, subject large
  in frame, mount rigid (obico.io/blog/how-obico-ai-failure-detection-works).

### Resolution vs. what the model actually consumes
- VLM image tokens scale with pixels: e.g. Qwen2.5-VL-style counting — 1024×1024 ≈ 1.4k tokens,
  1920×1080 ≈ 2.7k, **3840×2160 ≈ 10.5k uncapped** (capped to ~1.2k with `max_pixels`);
  GPT/Claude/Gemini each have their own patch/tile rules
  (gpusmith.com/articles/en/vision-language-model-serving-memory-image-tokens,
  sciotex.com/vlm-token-usage, roboflow.com/blog/image-token-cost-vlm).
- Practical rule: **capture at native resolution, archive full-res, downscale for the model**
  (1080p-class is plenty for "what is happening"; keep 4K/12MP only for crop-zoom inspection of
  a region of interest).
- Output tokens dominate cost/latency far more than image prefill
  (arxiv.org/html/2611.00036 — decode is 86–97% of VLM energy; output length is the main lever)
  → the agent should answer in **short structured verdicts**, not prose.
- Batch images where the serving stack supports it (this setup's memory note: the self-hosted
  deepseek-v4-flash-vision endpoint handles up to 4 images per request).

## 4. Camera options (Mac-only; no Pi)

| Tier | Examples | Pros | Cons | Fit |
|---|---|---|---|---|
| Consumer USB webcam | EMEET S600 (already owned), Logitech BRio-class | cheap, UVC plug-and-play, AVFoundation works | compressed 4K, small sensor, fixed AF lens, no hardware controls on macOS (see README findings) | **overview / wide shots** at 1080p–1440p |
| IP / PoE camera | any RTSP cam; Frigate-style NVR pattern (frigate.video, docs.frigate.video) | networked, no USB bandwidth issue, often IP-rated, main+sub stream split | H.264 compression, latency, needs power-over-Ethernet cabling to the machine | machine-interior wide view, always-on recording |
| Industrial USB3/GigE machine-vision camera | Basler ace/dart (**pylon supports macOS**, USB3 Vision + GigE — docs.baslerweb.com/pylon-software-suite), FLIR (**Spinnaker supports Apple Silicon macOS**, flir.com application note) | real sensors (global shutter options), C-mount optics, trigger/strobe, exposure control via SDK, not UVC | $$$ (~$300–1000+/cam), SDK integration (not plain UVC — Rust story weaker; FFI or helper process), no AF | **tool/workpiece close-ups**, the quality tier |
| Turnkey CNC camera systems | Rotoclear C2/C Pro (dual heads inside machine, ONVIF, **open API** — rotoclear.com), Theory 168 "Shop Vision"/Perfect Zero ($795–$2,295: IP68 coolant-resistant 1080p cam w/ IR, USB-to-hub, **trainable AI state detection**, webhook alerts — theory168.com), UYAR Vision (uyarvision.com) | built for coolant/chips/vibration, proven in shops, some have APIs | closed software, subscription/cloud tendencies, less flexible than DIY | reference designs + "buy vs build" benchmark |
| ~~Raspberry Pi camera arrays~~ | — | — | — | **excluded by user constraint** |

CNC-environment checklist distilled from the turnkey products (Shop Vision, Rotoclear):
IP65+ sealed housing, hydrophobic/anti-fog window, coolant- and chip-resistant, IR or dedicated
light, magnetic/vibration-damped mount, long (5 m+) shielded cable, hub outside the machine.

## 5. Multi-camera on one Mac — bandwidth and macOS capture facts

### This machine (measured today via `ioreg -p IOUSB`)
- Three xHCI host controllers (`AppleT6050USBXHCIAUSS`, two× `AppleT8142USBXHCI`); **two are
  idle** → plenty of independent lanes available.
- S600: USB 2.0 tree of the TBT5 dock, deep hub cascade, shared with audio + 2.5G LAN.
- Dock USB 3.x tree present (`USB3 HUB@00200000`, currently LAN + storage).
- **Rule for the build:** put bandwidth-hungry cameras on different controllers (direct TB port
  or a dock's USB 3.x side), never daisy-chain cameras through one USB 2.0 hub; one overview cam
  on the existing USB 2.0 side is fine at 1080p MJPEG.

### General bandwidth rules (wikiwebcam.org/tips/webcam-usb-bandwidth-sharing)
- USB bandwidth is **shared per controller/hub**; UVC reserves isochronous slices, so one
  high-res cam can starve the rest. Spread cameras across controllers; avoid hubs for multiple
  cameras; prefer USB 3.0 (≈10× USB 2.0) and compressed formats (MJPEG/H.264) for high-res modes.
- Rough figures: uncompressed 1080p30 YUY2 ≈ 1 Gb/s (impossible on USB 2.0 — hence webcams
  switch to MJPEG/H.264); 1080p30 MJPEG typically 20–60 Mbit/s — several such streams fit
  comfortably on one USB 3.x controller.

### macOS software constraints
- **`AVCaptureMultiCamSession` does not exist on native macOS** (Apple docs list iOS/iPadOS,
  Mac Catalyst, tvOS, visionOS — Catalyst ≠ native AppKit). On macOS, multi-device capture means
  **one `AVCaptureSession` per device** (or manually wired multiple `AVCaptureConnection`s —
  stackoverflow.com/q/11071202).
- danielcosenza.com/posts/mac-avcapture-session-pipeline/ (Oct 2026): serialize all session
  work on one queue, `startRunning()` blocks, separate session work from frame processing,
  treat device-unplug/interruption as normal state transitions, re-resolve devices by identity
  (names/indices are not stable).
- Pitfalls already banked in this repo's README (delegate not retained; set format after
  `startRunning()`; config changes from inside the delegate stall the stream; AF/AE settle time)
  all apply ×N when running several cameras. **Budget ~1 s for AF/AE convergence after the
  format switch, then ~3.5 s before locking exposure and ~1 s more before the grab** — the
  4.5 s + 1 s shape in `capture.swift`, and the implemented default (`settle_ms` 4500 +
  `lock_delay_ms` 1000).
- Camera privacy (TCC): a Rust binary run from a terminal needs Camera permission for that
  terminal/launchd context, same as the Swift scripts did.

## 6. Existing webcam MCPs — multi-camera and switching landscape

Researched 2026-12-09 (READMEs read directly):

| Project | Stack | Multi-camera model | Switching | Settings control | Traction / notes |
|---|---|---|---|---|---|
| **13rac1/videocapture-mcp** | Python, OpenCV, MCP Python SDK | **named persistent connections**: `open_camera(device_index, name)` → `connection_id`; `capture_frame(connection_id)`; `list_active_connections` | per-call by connection id (implicit) | `get/set_video_property` (OpenCV props; limited on macOS) | 20★/10 forks; still-image only; **best tool-surface design for multi-cam** |
| **kmizu/mcp-web-cam** | TypeScript, ffmpeg | single "current camera" + `device` param on tools | `select_camera` opens a **human-facing web UI** (live previews), then persistent selection | `set_camera_settings`: brightness/contrast/saturation/hue/gamma/sharpness/WB/exposure/gain/focus — but these are **ffmpeg image filters / DShow-v4l2 props, not macOS UVC hardware controls** | 1★, 4 commits; requires `brew install ffmpeg`; rich-looking surface, weak macOS reality |
| **pavel-kirienko/webcam_mcp** | Python, PyPI `webcam-mcp`, SSE transport | **one camera per process** (`--camera-index` at startup) | none at runtime (restart with another index) | none (resolution fixed by CLI flags) | 6★, 23 commits, CI, MIT; stated use case = "debug cyberphysical systems, monitor environments" — closest philosophy to ours; `take_photo`, `record_video(duration)` → JPEG frame list |
| SrmTech-git/MCP-Camera-Feeds | TypeScript/node | multiple **remote webcam URLs** (aquarium cams) | explicit `switch_camera`, `list_cameras` | none | pattern inspiration only (observation logging tools) |
| NingZiXi/camera-mcp | TS, ffmpeg/DShow | list → capture → record | index-based | ffmpeg filters | Windows-only |
| jkoets/Camera-MCP-Server | Python | single cam | none | none | weak (assessed 2026-12-09 session) |

**What nobody does (the gap for a custom MCP):**
1. **Stable camera identity.** All of them key on device index, which drifts across hotplug and
   reboots. macOS exposes a stable `AVCaptureDevice.UniqueID`; a real multi-cam service must
   map names → unique IDs and survive replug.
2. **Warm multi-session with instant switching.** Opening a session costs ~1 s (plus AF/AE
   settle). Keeping N sessions alive and grabbing on demand is what makes "look at camera B now"
   usable by an agent.
3. **Settle/convergence logic.** Format switch → wait → AF/AE converge → (optionally lock
   exposure) → grab. This repo's `capture.swift` proves the timing matters; no MCP encodes it.
4. **Image-quality metadata.** Report actual captured resolution, pixel format (raw vs MJPEG),
   and whether the frame needed settle, so the agent knows the provenance of what it sees.
5. **True hardware control on macOS.** From the Swift SDK, AVFoundation exposes only
   continuous AF + AE modes on this class of device; the P1 Rust server adds WB mode, zoom,
   focus-manual and exposure bias via runtime `objc` (see the note above). An honest MCP
   should expose exactly what the backend can write instead of ffmpeg-filter pretending.

## 7. Decision-loop patterns to borrow

- **Obico (3D-printer failure detection)** — capture frame every 30–60 s → model confidence →
  threshold → notify / auto-pause → log timeline. Camera placement guidance (side angle,
  subject large in frame, rigid mount). Simple, proven loop shape.
  (obico.io/blog/how-obico-ai-failure-detection-works)
- **Deterministic CV prefilter + VLM agent** (NVIDIA Jetson Thor PCB-inspection example,
  github.com/adithya-zededa/gtc-genai-thor-pcb): pure-CV observation loop (motion, presence,
  IoU tracking) fires events; the VLM only gets called when something happened, and decides
  inspect/classify/alert **via MCP tool calls**. Keeps token spend and latency sane on a
  always-on monitor. This is the architecture template for the CNC agent.
- **Video-agent framing** (cyberwave.com/blog/video-agents-physical-world): "cameras see
  everything but understand nothing" — VLMs add natural-language reasoning over footage instead
  of per-defect trained models. Good for the long tail of "what went wrong" questions.
- **Industrial benchmark** (heidenhain.com VT 122 + Visual Tool Check): AI flank-wear
  measurement from an in-machine camera, evaluated on the control's screen — shows what a
  mature shop deployment looks like; Roboflow's tool-wear page (roboflow.com/ai/tool-wear-detection)
  shows the same idea as deployable vision models (edge/on-prem/API).
- **This setup's VLM endpoint:** self-hosted DGX cluster via the ssh tunnel
  (`127.0.0.1:18000/v1`, re-check with `show-endpoint.sh` in the dgx-spark-cluster repo; model id
  changes with the engine). Vision-capable, batches up to 4 images per request (memory note —
  verify before relying on it).

## 8. Recommended architecture (phased)

**Phase 0 — right now, $0:**
- Keep the S600 as the **overview camera**. Run it at native **1080p or 1440p**, not 4K.
- Add cheap directional LED light aimed at the work area; verify sharpness with the textured
  target test (the still-open capture from the handoff — camera must not contain people).
- Mount rigidly, elevated side angle, subject large in frame (Obico guidance).

**Phase 1 — the Rust MCP (the requested build):**
- `rmcp` server exposing, roughly:
  - `list_cameras()` → name, **stable unique ID**, bus/speed, supported formats;
  - `capture(camera, ?settle_ms, ?max_width, ?format)` → image (base64 for the model) +
    saved file path + **quality metadata** (actual res, format, settle used);
  - `list_connections()` / warm-session management, `open`/`close`;
  - settings only where honestly exposed (AF mode, AE lock).
- Backend: `nokhwa` native UVC (AVFoundation/V4L2/MSMF) for portability; keep the option of an
  AVFoundation FFI layer later for settle/lock semantics nokhwa doesn't expose.
- Transport: stdio for local agent use; Streamable HTTP later if the camera box is separate.

**Phase 2 — the quality tier (when budget allows):**
- One **industrial USB3 camera** (Basler/FLIR, global-shutter option, C-mount lens, fixed focus)
  + LED/dark-field lighting for tool and workpiece close-ups. Note: these are GenICam SDK cams,
  not UVC — integration via pylon/Spinnaker (both have macOS support) likely through a small
  helper process rather than pure-Rust UVC.
- Optionally one **IP camera** inside/above the machine for always-on wide coverage
  (Frigate-style main/sub stream split if recording is wanted).

**Phase 3 — the agent loop:**
- Deterministic prechecks (frame-diff motion, presence, exposure sanity) gate VLM calls to the
  DGX endpoint; VLM returns short structured verdicts; alerts on state changes; ring buffer of
  frames retained for review (Obico + Jetson patterns).

## 9. Rust implementation notes (for the upcoming build)

- **MCP layer:** `rmcp` (official `modelcontextprotocol/rust-sdk`, 4.2k★, manifest pin 3.12,
  locked 3.13.0) — tokio runtime, `#[tool]`/`#[prompt]` proc macros, `schemars` JSON Schema,
  implements spec `2026-07-28` with back-compat to `2025-11-25`; stdio + Streamable HTTP
  (axum) transports. 2026 tutorial: eseospace.com/blog/build-mcp-server-rust.
- **Capture layer:** `nokhwa` 0.10.11 — "Simple-to-use, cross-platform Rust Webcam Capture
  Library"; backends: V4L2 (Linux), MSMF (Windows), **AVFoundation (macOS)** native, plus an
  OpenCV fallback backend; `nokhwa_initialize()` must be called first on macOS; `Camera` struct
  for frame reads. (docs.rs/crate/nokhwa/latest, github.com/l1npengtul/nokhwa)
- **Port the Swift hard-won lessons** (README pitfalls): retain delegates/handles; set format
  after start; settle ~1 s + AF/AE convergence before trusting a frame; device config off the
  frame-callback path; expect TCC camera-permission prompts for whatever process runs the binary.
- **Image pipeline:** encode with `image`/`zune-jpeg`; downscale for VLM payloads, keep full-res
  on disk; MCP image content = base64 per spec.
- **Rejected alternatives:** ffmpeg subprocess per capture (kmizu's approach — slow startup, no
  native macOS control anyway), OpenCV FFI (heavy dependency for marginal gain over nokhwa).

## 10. Sources

- EMEET S600 specs: emeet.com product/support pages; amazon.com.au listing (B0CYQ5P6T7)
- USB topology facts: local `ioreg -p IOUSB` on this machine, 2026-12-09
- USB bandwidth sharing: wikiwebcam.org/tips/webcam-usb-bandwidth-sharing
- Fake/interpolated 4K: webcamtest.com, qztsecurity.com, dashcaminsight.com
- Shutter types: whitepapers.axis.com, roboflow.com/comparison/global-shutter-vs-rolling-shutter,
  baslerweb.com learning center, cognex.com machine-vision-hardware-components starter guide,
  krieer.com blog
- Lighting: rellingsystems.com/resources/vision/lighting-guide, roboflow.com/blog/machine-vision-lighting-types
- macOS capture: developer.apple.com (AVCaptureMultiCamSession — platform list),
  stackoverflow.com/q/11071202, danielcosenza.com/posts/mac-avcapture-session-pipeline/
- Industrial cams on macOS: docs.baslerweb.com/pylon-software-suite,
  flir.com Spinnaker macOS application note
- CNC camera products: rotoclear.com (C2, C Pro), theory168.com/perfect-zero/shop-vision,
  uyarvision.com, axiocnc.com/docs (RTSP/MJPEG in CNC control)
- MCP landscape: github.com/13rac1/videocapture-mcp, github.com/kmizu/mcp-web-cam,
  github.com/pavel-kirienko/webcam_mcp, github.com/SrmTech-git/MCP-Camera-Feeds,
  github.com/NingZiXi/camera-mcp, github.com/jkoets/Camera-MCP-Server
- Rust: github.com/modelcontextprotocol/rust-sdk (rmcp), docs.rs/crate/rmcp,
  docs.rs/crate/nokhwa, eseospace.com/blog/build-mcp-server-rust
- Agent/VLM patterns: obico.io blog, github.com/adithya-zededa/gtc-genai-thor-pcb,
  cyberwave.com/blog/video-agents-physical-world, roboflow.com/blog/vision-language-models-in-manufacturing,
  heidenhain.com VT 122 press release, roboflow.com/ai/tool-wear-detection
- VLM token economics: gpusmith.com VLM serving article, sciotex.com/vlm-token-usage,
  roboflow.com/blog/image-token-cost-vlm, arxiv.org/html/2611.00036
- NVR pattern: frigate.video, docs.frigate.video/configuration/cameras