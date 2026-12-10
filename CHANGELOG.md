# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `capture_many` for 1–8 cameras in one call, with per-camera results and up
  to four inline images.
- `capture_sequence` for 2–8 frames from one camera with an optional interval.
- `capture_video` records native H.264 MP4 clips (500 ms–30 s) without ffmpeg,
  with optional exposure lock, up to four inline keyframes, and a `file://`
  `resource_link` for video-capable clients.
- `extract_video_frames` and `video_info` for saved MP4s; `list_captures` and
  `delete_capture` now handle both PNGs and MP4s.
- `wait_for_change` baseline/poll tool returning `changed`, `score`, `samples`,
  and before/after frames.
- `set_camera_label`, `list_captures`, and `delete_capture`.
- Region crops and `mean_luma`/`sharpness` metrics on captures.
- Semantic labels, `formats_total`/`formats_truncated`, and
  `controls_writable` in `list_cameras`.
- Schema defaults for settle, inline width, lock exposure, save, and wait
  parameters.

### Fixed

- Zero-width control ranges (for example S600 zoom/bias) no longer advertise
  `manual_supported` or leak `f32::MAX` defaults.
- A pre-mutation validation error (rejected format/control) no longer cools a
  warm session and resets a manual exposure lock.
- `exposure_lock_reason` now explains an already-locked exposure when the call
  did not request a lock.

## [0.1.0] - 2026-12-10

> **Not yet tagged or published.** No `v0.1.0` tag or GitHub release exists; the
> `[Unreleased]` entries above are not in a published release.

First public release (pending tag).

### Added

- MCP stdio server for macOS webcams with six tools: `list_cameras`,
  `open_camera`, `capture_photo`, `get_camera_settings`, `set_camera_settings`,
  `close_camera`.
- Stable multi-camera identity across reconnects and warm sessions with a
  settle/lock pipeline; frame freshness enforced from the device PTS
  (`stale_frame` after 500 ms).
- Honest control reporting: unknown, read-only, unsupported, and rejected
  controls have distinct error codes; writes are read back before being
  reported as applied.
- Inline JPEG plus full-resolution PNG capture, `save: false`, `inline: false`,
  and a metadata-only JSONL audit log.
- Confined captures directory (0700/0600), config-dir lock, and bounded input
  validation.
- Universal macOS release workflow with checksums, GitHub OIDC provenance
  attestations, an install script, and a Homebrew formula template.

### Known limitations

- macOS only. AVFoundation is the only tested backend.
- Releases are ad-hoc signed; macOS may re-prompt for camera permission after
  an update until a Developer ID signature is added.
- The 4K readout of the EMEET S600 is soft at 1:1; see the README findings.
