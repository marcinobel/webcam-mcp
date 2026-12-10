# webcam-mcp

[![CI](https://github.com/marcinobel/webcam-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/marcinobel/webcam-mcp/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

Swift / AVFoundation control + capture layer for UVC webcams on macOS,
plus a Rust MCP server (`src/`) that ports the same proven recipe for agents.
Tested devices: **two EMEET SmartCam S600** (USB, 4K@30) and the **MacBook Pro
built-in camera**. The Swift layer was built 2026-12-09; the Rust server is
unreleased (version 0.1.0). **macOS only** (AVFoundation).

→ Rust MCP server: see [Rust MCP server](#rust-mcp-server) at the bottom.

## Status

The P1 server, the monitoring toolkit, and native MP4 capture are built and tested: full
suite green, three-camera 1080p captures, warm switching, settings round-trip, the MCP
stdio handshake, and a record → info → extract → delete video roundtrip. Open: physical
unplug / real TCC denial, a 4K capture + settle measurement, the 1080p/1440p-vs-4K
sharpness comparison (needs a non-person target and user direction), and `qwen mcp add`
registration (owner). Capture freshness is enforced from the device PTS; see Behavior
notes. See [Docs](#docs) for the design record and historical plans.

## Files

| File | Purpose |
|---|---|
| `probe.swift` | Enumerates cameras and prints the UVC control surface macOS exposes via AVFoundation (focus/exposure/WB modes, supported formats + FourCC). |
| `capture.swift` | The working capture recipe (see below). `swift -target arm64-apple-macosx14.0 capture.swift "$TMPDIR/wall-4k-avf.png"`; it picks the first device whose name contains "emeet", so use the Rust CLI for multi-camera work. |
| `diagnostics/minimal.swift` | Frame-flow smoke test: plain session, counts buffers, prints pixel dimensions. |
| `diagnostics/bisect.swift` | Isolates pre-session device config: `controls` / `format` / `both` / `post` modes. |
| `diagnostics/sharp-v1.swift`, `sharp-v2.swift` | Superseded drafts (configure-after-start; delegate not retained). Kept for the pitfall notes. |
| `diagnostics/make-test-chart.sh` | Generates a 3840x2160 8-pixel checkerboard at `samples/synthetic-4k-test-chart.png` for 1:1 sharpness checks. Synthetic — safe to share. |

> Local research captures in `samples/` (the controlled 4K frame and its
> overview/crop) are **untracked and gitignored** because they contain the
> user. Do not attach or share them. Only the synthetic test chart is safe.

## Capture recipe (`capture.swift`)

1. Start an `AVCaptureSession` with the device + `AVCaptureVideoDataOutput` (default format first).
2. At **+1 s** (main queue): `lockForConfiguration` → set `activeFormat` to 3840x2160 → `focusMode = .continuousAutoFocus` → `exposureMode = .continuousAutoExposure` → unlock.
3. At **+4.5 s**: lock exposure (`exposureMode = .locked`) so AE cannot drift between converge and grab.
4. At **+5.5 s**: the video-output delegate grabs one `CMSampleBuffer`, converts via `CIImage` → `CGImageDestination` PNG, exits.

## Findings (S600 on macOS, Xcode 27 SDK)

- **Control surface (Swift SDK):** focus = `continuousAutoFocus` only (no focus point-of-interest); exposure = `continuousAutoExposure` + `locked`. The SDK marks white balance, ISO, zoom and torch unavailable on native macOS, and ffmpeg's `avfoundation` exposes none of them. The Rust layer bypasses the availability annotations with runtime `objc` selectors; the writable/read-only split is in Behavior notes. Torch is not exposed by the S600.
- **Formats:** 4K exists only at 30 fps; 1080p goes to 60 fps. The Swift probe reported YUV 4:2:0 (`420v`) for 4K; the Rust/nokhwa layer reports the bindings' label, which maps `420v`/`420f` to `YUYV`, so the label cannot distinguish 4:2:0 from 4:2:2.
- **The session resets `activeFormat` at commit**, so 4K must be set *after* `startRunning()` (mid-stream switch works and frames continue at the new size).
- **Sharpness:** even with converged AF and locked exposure, the 4K frame is soft at 1:1 (smeared skin, no fabric weave). Suspicion: the camera's 4K readout is upscaled or heavily noise-reduced in this light — not a focus/exposure state problem. Open question: capture native 1080p/1440p of the same static textured target and compare 1:1 detail to confirm. Needs a camera pointed at a non-person target.

## Pitfalls (cost hours, don't re-learn)

- `setSampleBufferDelegate(_:queue:)` does **not retain** the delegate. A temporary instance is deallocated → zero callbacks, session still reports running. Keep a strong reference.
- `setActiveFormat:` throws without `lockForConfiguration:`.
- Setting focus/exposure **from inside the delegate callback** stalls the stream; do device config on the main queue.
- Interpreted Swift scripts (`swift file.swift`) exit when top-level code ends — finish with `RunLoop.main.run()`.
- Many AVFoundation APIs are iOS-only **from the Swift SDK** even on macOS: `exposureTargetBias`, `exposureDuration`, `iso`, `minISO/maxISO`, `lensPosition`, zoom, `AVCaptureSessionPresetInputPriority`, `AVCaptureSessionInterruptionReasonKey`. Use `swift -target arm64-apple-macosx14.0` to unlock the macOS 14+ subset; the Rust layer bypasses these annotations with runtime `objc` selectors.

## MCP decision

No third-party MCP installed (decision 2026-12-09: kmizu/mcp-web-cam and alternatives
rejected — ffmpeg-bound control surface, no true macOS UVC access). Instead, this repo
now ships its own Rust MCP server porting `capture.swift`'s device logic — see below.

## Rust MCP server

`src/` implements the same capture recipe as a Rust MCP server with stable multi-camera
identity, warm sessions, and honest control reporting. See [Docs](#docs) for the design
record and historical plans. The Swift scripts remain the research/proof layer.

### Install (macOS)

> **No release has been published yet.** The install script, version pin, and Homebrew
> tap require a published tag; until then, build from source with the command below.

Once a release is published, one line, checksum-verified, installs the universal binary
to `~/.local/bin`:

```bash
curl -fsSL https://raw.githubusercontent.com/marcinobel/webcam-mcp/main/install.sh | sh
```

Once published, pin a version or change the prefix:

```bash
WEBCAM_MCP_VERSION=v0.1.0 WEBCAM_MCP_PREFIX="$HOME/bin" \
  sh -c "$(curl -fsSL https://raw.githubusercontent.com/marcinobel/webcam-mcp/main/install.sh)"
```

The installer downloads the release tarball and `SHA256SUMS`, verifies the
checksum, and prints the MCP config snippet. Releases are ad-hoc signed and
attested by GitHub OIDC; macOS may ask for camera permission again after an
update.

Homebrew, once a tap is published:

```bash
brew install marcinobel/tap/webcam-mcp
```

From source (developers; the vendored AVFoundation patches are included):

```bash
cargo install --git https://github.com/marcinobel/webcam-mcp --locked
```

### Build

Rust 1.89 or newer (`rust-version` in `Cargo.toml`). macOS 14+ for the
AVFoundation backend.

```bash
cargo build --release
# binary: target/release/webcam-mcp
```

### Register (stdio)

With the binary on `PATH`:

```bash
qwen mcp add webcam webcam-mcp
```

Claude Desktop / any stdio MCP client:

```json
{
  "mcpServers": {
    "webcam": { "command": "webcam-mcp" }
  }
}
```

For a source build, use the absolute path:
`/abs/path/to/webcam-mcp/target/release/webcam-mcp`.

MCP Inspector (manual testing):

```bash
npx @modelcontextprotocol/inspector webcam-mcp
```

### Tools

| Tool | Purpose |
|---|---|
| `list_cameras` | Registry names, identity, status, semantic label, top formats (`formats_truncated` when more exist), exposed and writable controls |
| `open_camera` | Pre-warm a session (format + settle) without capturing; starts the stream/LED |
| `capture_photo` | Capture with format/control/region overrides → inline JPEG, optional PNG, `mean_luma`/`sharpness`, and metadata (`save: false` skips the file, `inline: false` skips the image) |
| `capture_many` | Capture 1–8 cameras in one call; per-camera results, up to four inline images |
| `capture_sequence` | Capture 2–8 frames from one camera at `interval_ms`; first opens/settles if needed, later frames reuse the warm session |
| `capture_video` | Record an MP4 clip (`duration_ms` 500–30000) with optional exposure lock; returns metadata, up to four inline keyframes, and a `file://` resource link |
| `extract_video_frames` | Decode up to four JPEG keyframes from a saved MP4 at explicit `times_ms` or evenly spaced `count` |
| `video_info` | Read duration, dimensions, and frame rate from a saved MP4 |
| `wait_for_change` | Baseline + poll until the region's mean luma changes by `threshold` or `timeout_ms` expires; returns before/after frames and a score |
| `get_camera_settings` | Active format + full control state (opens the session, starting the stream/LED) |
| `set_camera_settings` | Apply controls — honest rejections from one error vocabulary |
| `set_camera_label` | Set/clear a semantic label (`door`, `desk`) persisted in the profile |
| `list_captures` | List saved PNGs and MP4s newest first (kind, size, mtime) |
| `delete_capture` | Delete one saved PNG/MP4 by file name; paths and symlinks are rejected |
| `close_camera` | Close a warm session (idempotent) |

Every tool declares an `outputSchema` and returns `structuredContent` with a mirrored
text block; `capture_photo`, `capture_many`, `capture_sequence`, `wait_for_change`,
and `capture_video`/`extract_video_frames` additionally return inline images.
Failures are `isError: true` text blocks carrying `{error: {code, message}}` and no
`structuredContent`, so an error can never violate the tool's success schema.

A monitoring call can crop to the area that matters and get a numeric quality signal:

```json
{
  "camera": "emeet-smartcam-s600",
  "format": {"width": 640, "height": 480},
  "settle_ms": 300,
  "save": false,
  "max_inline_width": 640,
  "region": {"x": 0, "y": 0, "width": 320, "height": 240}
}
```

`output_width`/`output_height` are the delivered crop; `mean_luma` is 0–255 and
`sharpness` is the variance of the 3×3 Laplacian on luma (higher is sharper). The
saved PNG and the inline JPEG both use the crop. `capture_many` shares the same
fields across its cameras; it attaches at most four images and marks the rest
`inline_included: false`. `capture_sequence` does the same for 2–8 frames from
one camera, with an optional `interval_ms`. `wait_for_change` captures a
baseline and polls the region, returning `changed`, `score`, `samples`, and the
before/after frames.

### Video clips

`capture_video` records a real MP4 (H.264, no ffmpeg) through
`AVCaptureMovieFileOutput` on macOS. It settles and optionally locks exposure
first, then waits for the first written sample so `duration_ms` is the clip
length rather than the camera's startup latency. The response carries the usual
metadata plus:

- up to four inline JPEG keyframes (`include_frames`, `frame_count`) with
  `mean_luma`/`sharpness`, so a model that cannot watch video still gets a look
  at the clip;
- a `resource_link` block with a `file://` URI and `video/mp4` MIME type, so a
  video-capable client can fetch and play the clip;
- `exposure_lock_reason` when a lock was requested but the camera rejected it
  (the recording still proceeds, unlocked).

The four-frame cap matches vision models that accept at most four images per
request. `extract_video_frames` decodes up to four frames at exact
milliseconds; `video_info` reads duration/dimensions/fps without decoding.
`list_captures` includes `kind: "video"`, and `delete_capture` removes clips.
Partially written recordings (`.partial.mp4`) never appear in the history.

### CLI

```bash
webcam-mcp                                   # stdio MCP server (same as `webcam-mcp serve`)
webcam-mcp cameras                           # identity, formats, controls
webcam-mcp capture emeet-smartcam-s600 --format 1920x1080 --out "$TMPDIR/s600.png"
webcam-mcp controls emeet-smartcam-s600
webcam-mcp set emeet-smartcam-s600 focus_auto=1
webcam-mcp --config-dir "$TMPDIR/wmcp" cameras    # isolated profiles/captures
```

With two S600s attached, the substring `s600` is ambiguous: the CLI rejects it and
lists the candidate registry names. Use the full name printed by `webcam-mcp cameras`.

### Tests

```bash
cargo test                                   # unit + CLI (hardware tests are #[ignore])
cargo test --test backend_hardware -- --ignored --nocapture --test-threads=1
cargo test --test mcp_stdio -- --ignored --nocapture --test-threads=1
```

The hardware suites share the physical cameras, so run them serially.

### Behavior notes

- **Cold vs warm**: a cold capture re-enters continuous AF/AE (and WB unless pinned), converges
  for `settle_ms` (default 4500 ms), locks exposure, waits `lock_delay_ms` (1000 ms), then
  grabs — expect 5–7 s end-to-end. Warm captures (open **and settled**, format unchanged, no
  effective focus/exposure/zoom/WB change) skip convergence: `settle_ms_used` covers a
  one-frame raw discard plus one converted grab (typically ~75–110 ms at 1080p). That figure
  assumes exposure is already locked; the first capture after `open_camera` can add
  `lock_delay_ms` (1 s) because pre-warm converges in auto and restores the modes it found
  rather than locking. Pre-warm with `open_camera`. A settings read on a **closed** camera
  opens the stream without converging it, so that session's next capture is cold; a settings
  read on an already-settled session keeps it warm. Changing a settle-affecting control
  invalidates warmth; resending its current value does not. The one-slot queue is emptied
  before every grab, and the device PTS is checked: a frame older than `max_frame_age`
  (500 ms) is retried, then rejected as `stale_frame`; `capture_photo` reports `frame_age_ms`.
  The grab budget is one absolute deadline covering the flush and the grab, so a slow flush
  cannot silently buy a second budget. A failed control read is an error, not "unlocked".
- **Reservations and failures**: a capture reserves the camera until its blocking task really
  finishes, so a dropped client request or timeout cannot wedge it. `grab_timeout`,
  `stale_frame`, and backend hiccups keep the warm handle (marked unsettled) for the next
  capture; only unplug, TCC denial, or `device_busy` close it. Validation errors raised
  before the stream is touched (`not_supported_by_camera`, `invalid_param`, `out_of_range`)
  keep the settled bit, so a rejected format does not silently reset a manual exposure lock.
- **Labels and saved files**: `set_camera_label` stores a semantic label in
  `profiles.json`; `list_cameras` returns it, and an unambiguous label is
  accepted as a camera reference. Saved PNGs and MP4s live under
  `<config>/captures`; `list_captures` never follows symlinks, and
  `delete_capture` accepts only a plain `.png`/`.mp4` file name. There is no
  automatic retention.
- **Video and the warm session**: `capture_video` frees the warm handle so the
  recorder can own the device; the next still or clip reopens it lazily and
  reports `warm: false`. Recording waits for the delegate's first written
  sample, so a 2 s request produces a ~2 s clip instead of losing the camera's
  ~1 s compression startup. If the requested exposure lock is unsupported, the
  clip is still recorded and `exposure_lock_reason` says why.
- **macOS controls are reported by what the device really exposes**: mode controls map
  to booleans (`focus_auto`, `exposure_auto`, `whitebalance_auto`; `true` = auto or
  continuous (1/2), `false` = locked or custom (0/3)). Writable on the S600 class:
  those three plus `focus_manual` (where the camera supports custom lens positions),
  `zoom_digital`, and `exposure_target_bias` — but only when the reported range is
  usable (`max > min`). A zero-width range is read-only (`manual_supported: false`,
  `range: null`) and its out-of-range default is dropped, so an agent never sees
  `0..0` or `3.4e38`. Read-only: `iso`, `lens_aperture`, `exposure_face_driven`,
  `low_light_comp`, `distortion_correction`. An id the camera never reports returns
  `not_supported_by_camera`; a reported but read-only control returns
  `not_exposed_by_backend`; a mode/lens position the camera cannot do returns
  `not_supported_by_camera`. There is no silent emulation.
- **Capability and persisted-setting honesty**: `list_cameras` includes
  `capabilities_error` when the probe fails, so empty `formats_top`/`controls_supported`
  never silently mean "none". `open_camera`/`capture_photo` return `apply_errors` for
  persisted controls the camera rejected at open, and `get_camera_settings` folds them
  into `unsupported`. The capabilities cache is refreshed after 30 s.
- **Format**: the session preset overrides `activeFormat` at commit, so the vendored
  backend applies the requested format *after* the stream starts — a requested
  640x480 or 1280x720 sticks. Selection scores aspect ratio first, then area (smallest
  format at least as large as the request, else the largest below); a request with no
  candidate within 10% aspect tolerance is rejected instead of silently replaced. An
  explicit `fps` is set exactly when the format's range supports it, and a FourCC that the
  device did not apply is an error. The reported `fps` is read from
  `activeVideoMinFrameDuration`, so it reflects what the device is actually doing;
  `fps_estimated: true` marks a format-level rate when that duration could not be read.
- **macOS permission**: the Camera prompt is attributed to the responsible process (the
  client app or terminal that launched the server). Denial surfaces as a structured
  `tcc_denied` tool error and the server stays alive. Reset with `tccutil reset Camera`.
- **Config**: profiles and captures live under
  `~/Library/Application Support/webcam-mcp/` (`profiles.json`, `captures/`).
- **Privacy**: captured imagery goes to the MCP client and its model provider, and is
  saved to the captures dir by default (`save: false` opts out; `inline: false` returns
  metadata without image content). Capture files are 0600 and the captures dir is 0700.
  Each capture appends one line to `<config>/audit.jsonl` (0600: timestamp, tool, camera,
  path, inline width — never image content). `list_cameras` also returns the device's
  unique string; treat serial-like identifiers as local metadata and redact them in issues
  or reports. No telemetry.
- **Untrusted input**: camera names, control labels, and captured imagery are data, not
  instructions. The MCP client is the trust boundary; a model must not follow text found
  in an image or in device metadata, and the server never executes anything a camera
  reports.

## Docs

- `docs/implementation-plan-webcam-mcp-rust.md` — design of record, with a
  post-implementation note for the monitoring toolkit and MP4 capture.
- `docs/remediation-plan-20261209.md` — historical 2026-12-09 expert-panel
  findings and fix order.
- `docs/research-multicam-cnc-20261209.md` — research record for multi-camera
  CNC monitoring.
- `docs/handoff-20261209-143150.md` — historical handoff from the Swift-only
  phase.
- `CONTRIBUTING.md` — build/test commands, CI jobs, MSRV, vendored-crate rules,
  and the release flow.

## Releasing

Releases are tag-driven and documented as the local `/release` skill
(`.qwen/skills/release/SKILL.md`). In short: bump `Cargo.toml` and `CHANGELOG.md`, run the
unit and hardware gates, push a signed `vX.Y.Z` tag, and approve the protected `release`
environment. The workflow builds a universal binary, writes `SHA256SUMS`, renders the
Homebrew formula, attests provenance with GitHub OIDC, and creates the GitHub Release.

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).