# webcam-mcp

Swift / AVFoundation control + capture layer for UVC webcams on macOS,
plus a Rust MCP server (`src/`) that wraps the same proven recipe for agents.
Tested device: **EMEET SmartCam S600** (USB, 4K@30). Built 2026-12-09.

→ Rust MCP server: see [Rust MCP server](#rust-mcp-server) at the bottom.

## Files

| File | Purpose |
|---|---|
| `probe.swift` | Enumerates cameras and prints the UVC control surface macOS exposes via AVFoundation (focus/exposure/WB modes, supported formats + FourCC). |
| `capture.swift` | The working capture recipe (see below). `swift -target arm64-apple-macosx14.0 capture.swift <out.png>` |
| `diagnostics/minimal.swift` | Frame-flow smoke test: plain session, counts buffers, prints pixel dimensions. |
| `diagnostics/bisect.swift` | Isolates pre-session device config: `controls` / `format` / `both` / `post` modes. |
| `diagnostics/sharp-v1.swift`, `sharp-v2.swift` | Superseded drafts (configure-after-start; delegate not retained). Kept for the pitfall notes. |
| `samples/emmeet-4k-controlled.png` | Controlled 4K capture: AF+AE converged, exposure locked, true 3840x2160 frame. |
| `samples/emmeet-4k-controlled-view-1280.png` | 1280px overview render of the same frame. |
| `samples/emmeet-4k-controlled-crop-1to1.png` | 1200x900 center crop at 1:1 — shows the 4K mode is soft (see Findings). |

## Capture recipe (`capture.swift`)

1. Start an `AVCaptureSession` with the device + `AVCaptureVideoDataOutput` (default format first).
2. At **+1 s** (main queue): `lockForConfiguration` → set `activeFormat` to 3840x2160 → `focusMode = .continuousAutoFocus` → `exposureMode = .continuousAutoExposure` → unlock.
3. At **+4.5 s**: lock exposure (`exposureMode = .locked`) so AE cannot drift between converge and grab.
4. At **+5.5 s**: the video-output delegate grabs one `CMSampleBuffer`, converts via `CIImage` → `CGImageDestination` PNG, exits.

## Findings (S600 on macOS, Xcode 27 SDK)

- **Control surface AVFoundation exposes:** focus = `continuousAutoFocus` only (no focus point-of-interest); exposure = `continuousAutoExposure` + `locked`. White balance, ISO, zoom, torch are **not** controllable in AVFoundation on native macOS (API-marked unavailable); ffmpeg's `avfoundation` exposes none of them either.
- **Formats:** 4K exists only as 3840x2160 @ 30 fps, YUV 4:2:0 (`420v`). 1080p goes to 60 fps.
- **The session resets `activeFormat` at commit**, so 4K must be set *after* `startRunning()` (mid-stream switch works and frames continue at the new size).
- **Sharpness:** even with converged AF and locked exposure, the 4K frame is soft at 1:1 (smeared skin, no fabric weave). Suspicion: the camera's 4K readout is upscaled or heavily noise-reduced in this light — not a focus/exposure state problem. Open question: capture native 1080p/1440p of the same static textured target and compare 1:1 detail to confirm. Needs a camera pointed at a non-person target.

## Pitfalls (cost hours, don't re-learn)

- `setSampleBufferDelegate(_:queue:)` does **not retain** the delegate. A temporary instance is deallocated → zero callbacks, session still reports running. Keep a strong reference.
- `setActiveFormat:` throws without `lockForConfiguration:`.
- Setting focus/exposure **from inside the delegate callback** stalls the stream; do device config on the main queue.
- Interpreted Swift scripts (`swift file.swift`) exit when top-level code ends — finish with `RunLoop.main.run()`.
- Many AVFoundation APIs are iOS-only even on macOS: `exposureTargetBias`, `exposureDuration`, `iso`, `minISO/maxISO`, `lensPosition`, zoom, `AVCaptureSessionPresetInputPriority`, `AVCaptureSessionInterruptionReasonKey`. Use `swift -target arm64-apple-macosx14.0` to unlock the macOS 14+ subset.

## MCP status

No third-party MCP installed (decision 2026-12-09: kmizu/mcp-web-cam and alternatives
rejected — ffmpeg-bound control surface, no true macOS UVC access). Instead, this repo
now ships its own Rust MCP server wrapping `capture.swift`'s device logic — see below.

## Rust MCP server

`src/` implements the same capture recipe as a Rust MCP server with stable multi-camera
identity, warm sessions, and honest control reporting. Design of record:
`docs/implementation-plan-webcam-mcp-rust.md`. The Swift scripts remain the
research/proof layer.

### Build

```bash
cargo build --release
# binary: target/release/webcam-mcp
```

### Register (stdio)

Qwen Code:

```bash
qwen mcp add webcam /abs/path/to/webcam-mcp/target/release/webcam-mcp
```

Claude Desktop / any stdio MCP client:

```json
{
  "mcpServers": {
    "webcam": { "command": "/abs/path/to/webcam-mcp/target/release/webcam-mcp" }
  }
}
```

MCP Inspector (manual testing):

```bash
npx @modelcontextprotocol/inspector target/release/webcam-mcp
```

### Tools

| Tool | Purpose |
|---|---|
| `list_cameras` | Registry names, identity, status, top formats, exposed controls |
| `open_camera` | Pre-warm a session (format + settle) without capturing |
| `capture_photo` | Capture with format/control overrides → inline JPEG + full-res PNG + metadata |
| `get_camera_settings` | Active format + full control state |
| `set_camera_settings` | Apply controls — honest rejections from one error vocabulary |
| `close_camera` | Close a warm session (idempotent) |

Every tool declares an `outputSchema` and returns `structuredContent` with a mirrored
text block; `capture_photo` additionally returns the inline image.

### CLI

```bash
webcam-mcp                                   # stdio MCP server (same as `webcam-mcp serve`)
webcam-mcp cameras                           # identity, formats, controls
webcam-mcp capture s600 --format 1920x1080 --out /tmp/s600.png
webcam-mcp controls s600
webcam-mcp set s600 focus_auto=1
webcam-mcp --config-dir /tmp/wmcp cameras    # isolated profiles/captures
```

### Behavior notes

- **Cold vs warm**: a cold capture converges for `settle_ms` (default 4500 ms), locks
  exposure, waits `lock_delay_ms` (1000 ms), then grabs — expect 5–7 s end-to-end.
  Warm captures (open **and settled**, format unchanged, no effective focus/exposure/
  zoom/WB change) skip convergence: `settle_ms_used` covers only a raw queue flush plus
  one converted grab (typically ~75 ms at 1080p). Pre-warm with `open_camera`. A settings
  read opens the stream but does not converge it, so the next capture is cold; changing
  a settle-affecting control also invalidates warmth, while resending its current value
  does not.
- **macOS controls are reported by what the device really exposes**: mode controls map
  to booleans (`focus_auto`, `exposure_auto`, `whitebalance_auto`; `true` = continuous,
  `false` = locked), and the S600-class UVC controls are `iso`,
  `focus_manual` (where the camera supports custom lens positions), `zoom_digital`,
  `exposure_target_bias`, `lens_aperture` (read-only). Setting a control the backend cannot
  write returns `not_exposed_by_backend`; an unsupported control returns
  `not_supported_by_camera`. There is no silent emulation.
- **Format**: the session preset overrides `activeFormat` at commit, so the vendored
  backend applies the requested format *after* the stream starts — a requested
  640x480 or 1280x720 sticks. The reported `fps` is read from
  `activeVideoMinFrameDuration`, so it reflects what the device is actually doing.
- **macOS permission**: the Camera prompt is attributed to the responsible process (the
  client app or terminal that launched the server). Denial surfaces as a structured
  `tcc_denied` tool error and the server stays alive. Reset with `tccutil reset Camera`.
- **Config**: profiles and captures live under
  `~/Library/Application Support/webcam-mcp/` (`profiles.json`, `captures/`).
- **Privacy**: captured imagery goes to the MCP client and its model provider, and is
  saved to the captures dir by default (`save: false` opts out). No telemetry.