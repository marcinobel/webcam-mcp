# webcam-mcp

Swift / AVFoundation control + capture layer for UVC webcams on macOS.
Tested device: **EMEEP SmartCam S600** (USB, 4K@30). Built 2026-12-09.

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

No MCP installed (decision 2026-12-09: kmizu/mcp-web-cam and alternatives rejected — ffmpeg-bound control surface, no true macOS UVC access). If an MCP server is wanted later, wrap `capture.swift`'s device logic: multi-camera support is just a loop over `DiscoverySession.devices`.