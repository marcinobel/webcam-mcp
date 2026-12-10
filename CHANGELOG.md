# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0] - 2026-12-10

First public release.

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
