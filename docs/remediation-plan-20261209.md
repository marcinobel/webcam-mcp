# Remediation plan — expert-panel findings

Date: 2026-12-09. Source: the whole-project expert panel review of `d4293c2`
(38 merged findings: 35 confirmed, 2 not proven, 1 rejected; four rejected
sub-claims inside partial findings). This plan is the fix order and the
judgment calls; it does not change code by itself.

> **Status (2026-12-10):** historical planning record. The capture-correctness and lifecycle
> work it describes is reflected in the current P1 server; this is not a live task list.
> Current open items are in `README.md` under Status. The §6 owner decisions landed as
> shipped defaults: captures save by default, there is no automatic retention, and the
> server stays stdio-only. The current manifest and CI use Rust 1.89; §4.4's 1.88
> recommendation is historical. §8 is superseded: the repository is public and releases
> are tag-driven.

Finding numbers below refer to the panel report. The plan fixes every
confirmed finding, probes the two not-proven ones cheaply, and takes no action
on the rejected one. Anything that changes user-visible behavior or rewrites
history is gated on an owner decision (see §6).

## 1. Principles

1. **Correctness before features.** The capture contract (fresh frame, real
   convergence, requested format) is the product; fix it before hardening.
2. **One root cause, one fix.** Prefer draining the queue and using the PTS
   over adding heuristics. Prefer an RAII reservation over scattering cleanup.
3. **No silent behavior changes.** `save` defaults, retention, and history
   rewrites are decisions, not drive-by edits.
4. **Every phase ends green.** `cargo fmt --check`, `cargo clippy
   --all-targets`, `cargo test`, then the ignored hardware/stdio suites
   serially, then a release smoke capture.
5. **Vendored patches are project code.** Any change under `vendor/` gets a
   `vendor/README.md` entry, a unit test where the logic is pure Rust, and a
   hardware test where it needs a device.
6. **Do not over-engineer.** The rejected finding stays rejected; the
   not-proven crash paths get guards and probes, not a rewrite; `objc2` is a
   separate project, not a bug fix.

## 2. Phase 1 — Capture correctness (P0)

These are the findings that make the tool report something the device did not
do. Land them first; everything else builds on a trustworthy frame.

### 1.1 Freshness: drain the queue, use the PTS, reject stale frames (#1)

- Add a non-blocking drain to the vendored backend: `Camera::drain_frames()`
  (`try_recv` until empty) in `vendor/nokhwa/src/camera.rs` /
  `backends/capture/avfoundation.rs`.
- Redefine `CameraSession::flush` as "drain until empty, do not convert"; the
  default implementation may loop `grab()`, but the macOS override uses the
  raw drain.
- Propagate the wall-clock timestamp the vendored bindings already compute
  (`Buffer::capture_timestamp()`) into `Frame.timestamp`; compute
  `frame_age_ms = now - timestamp`.
- Add `SettleConfig.max_frame_age` (default two frame intervals, floor 100 ms).
  The final grab discards a frame older than the limit and retries; after the
  retry cap return a distinct `stale_frame` code (add it to the single error
  enum and schema).
- Use the raw drain in both the warm path and the cold post-lock flush; delete
  the "newly delivered" comments that are false.
- Expose `frame_age_ms` in `capture_photo` (optional field) so a client can
  see freshness even when the capture succeeds.
- Tests: mock two-slot FIFO with timestamps (flush drains, grab is fresh,
  stale rejection); hardware warm capture after a 10 s idle has a small
  `frame_age_ms`; cold capture after the 1 s lock delay has a frame captured
  after the delay.
- Docs: README behavior note and plan §7/§13; remove the known-limitation
  paragraph once the tests pass.

### 1.2 Cold-path convergence: re-enter AE/AF, restore on close (#2)

- Before `settle_discard` in the cold path and in `settle_only`, set
  `focus_auto = true`, `exposure_auto = true`, and (unless pinned)
  `whitebalance_auto = true`. A profile that explicitly pins a mode wins.
- Keep the lock after a capture (warm path expects it), but restore continuous
  modes on `close` and on eviction unless the profile pins them.
- When the device is already locked and the request did not ask for a lock,
  report `exposure_lock_reason = "already locked; no auto convergence"` instead
  of claiming a normal settle.
- Tests: hardware capture, change the lighting, capture again — mean luminance
  must adapt; mock mode persistence across sessions; close restores modes.
- Risk: changing the default mode sequence alters cold timing; measure the
  S600 and built-in before/after.

### 1.3 Format contract: select and verify what was asked (#4, #23, #35)

- `set_all_locked`: choose the format and its frame-rate range as one tuple;
  stop at the first full match; never pair a later format with an earlier
  range. If no range matches, return an error rather than setting an
  unsupported duration.
- `choose_format`: score by aspect-ratio mismatch first, then area (prefer the
  smallest format at least as large as the request, else the largest below);
  return `not_supported_by_camera` when no candidate is within tolerance.
  A 1280x720 request on a 1080p+VGA camera must choose 1080p, not VGA.
- Verify the FourCC after `set_format` by reading `active_format()`; a
  mismatch is `not_supported_by_camera`, not a silent success.
- Explicit `fps`: pass it to `set_all`, set `activeVideoMinFrameDuration` and
  `activeVideoMaxFrameDuration` to `1/fps` when the format supports it; reject
  when it does not. Keep the max-fps fallback only when `fps` was omitted.
- Assert `frame.width/height == actual_format.width/height`; report both and
  error on a mismatch.
- `set_format`: resolve and validate the target format before dropping the
  working camera; keep the old session if the rebuild fails.
- Tests: table-driven selection; hardware 640x480, 1280x720, 1920x1080@30 and
  @60; MCP repeated-format test; a mock frame/format mismatch case.

### 1.4 Control order, no-op writes, atomic invalidation (#13, #25)

- Define the order explicitly: format → value controls (bias, zoom,
  focus-manual) → mode controls (auto flags) → exposure lock.
- Skip `set_control` when the value is unchanged; still report it as applied
  (no-op) so the wire shape is stable.
- `set_settings`: return a `settle_affecting_change` flag from the closure and
  have `capture_inner` write `settled = false` in the same critical section
  that reinserts the session. No window where a concurrent capture sees the
  old settled bit.
- Tests: mock write counter (unchanged value is not written); order test with
  `exposure_target_bias` + `exposure_auto=false`; a concurrent
  set-then-capture test.

### 1.5 Deadlines and error propagation (#36)

- Check the deadline before `flush` and before every `grab`; pass the
  remaining budget into the backend where possible. A 2 s flush plus a 2 s
  read must not silently exceed the 5 s budget.
- Propagate `session.controls()` errors instead of `unwrap_or_default()`;
  a failed read is not "no previous value".
- Tests: a stalled mock source is bounded; a control-read failure surfaces
  instead of forcing a cold settle.

### 1.6 Reservation lifecycle (#14, #16, #20)

- Introduce an RAII `BusyGuard` that owns the `busy` entry and the `in_flight`
  counter; release on `Drop`. Use it in capture, close, and eviction.
- Close/eviction hold the reservation until the blocking close returns.
- Keep the session on transient errors (`GrabTimeout`, `Backend`); mark it
  unsettled and flush. Close only on `DeviceOffline`, `TccDenied`, or
  `DeviceBusy`.
- Tests: close during a capture; eviction during a capture; a `grab_timeout`
  keeps the next capture warm; a dropped future (timeout wrapper) releases the
  guard.

### 1.7 Reporting honesty (#22, #33, #34, #37)

- Unknown control: look it up in `controls()` first. Absent →
  `not_supported_by_camera`; present but not writable →
  `not_exposed_by_backend`. Make the mock match and update the server test.
- `list_cameras`: add `capabilities_error: Option<String>` (or a `notes`
  entry) when the probe fails; empty lists must not mean "no capabilities".
- Persisted controls: track open-time rejections and return them
  (`apply_errors` or an `unsupported` entry with the real reason).
- Mode mapping: only auto/continuous (1/2) are `true`; locked/custom (0/3) are
  `false`. Omit `default` for mode controls.
- `active_fps`: add `fps_estimated: bool` (or make `fps` optional) when the
  duration is invalid; do not report the advertised maximum as the actual rate.
- Capabilities cache: 30 s TTL or invalidate on open/format change.
- Tests: unknown id on macOS and mock; a capability probe failure; a persisted
  value rejected on open; custom exposure mode; invalid duration.

## 3. Phase 2 — Lifecycle and startup (P0/P1)

### 2.1 Start serving before enumerating; make TCC retryable (#3)

- `build_app` creates an empty registry and starts `serve_stdio`; spawn a
  background refresh task. Tools call `registry.ensure_ready()` with a short
  timeout and return `tcc_pending`/`backend_error` until ready.
- Replace the `OnceLock<Result<(), String>>` with a retryable state: cache
  success only; on failure, re-check `nokhwa_check()` on the next call.
  Distinguish `tcc_pending` (timeout) from `tcc_denied`.
- A non-TCC enumeration failure serves an empty list and logs; it does not
  exit the process.
- Tests: a fake backend with a delayed permission callback answers
  `initialize` first; a later grant recovers without restart; a non-TCC
  enumeration error leaves the server alive.

### 2.2 Replug and permission recovery (#7)

- On `DeviceOffline`/`TccDenied`, trigger a throttled `refresh()` before the
  next resolve; `list_cameras` refreshes at most once per second.
- Do not clear `present` for `TccDenied` (it is global permission state);
  clear `tcc_denied` when `nokhwa_check()` becomes true.
- Tests: hardware unplug/replug; mock offline/recover; permission revoke/grant.

### 2.3 Session lifecycle errors (#24)

- `AVCaptureDeviceInput::new`: pass a real `NSError` out-param, check the
  returned object and the error, map `AVError` domain/code to
  `tcc_denied`/`device_busy`/`device_offline`.
- `start()`: check `isRunning` (and `isInterrupted`) after `startRunning`;
  return `OpenStreamError` when it did not start.
- `is_stream_open`: check `isInterrupted` before the populated-session
  shortcut; on interruption, tear down and reopen (or return a distinct
  `session_interrupted` error).
- `lock()`: pass a real `NSError`, map the failure; keep the pre-check only as
  a fast path.
- Tests: hardware unplug/interruption; mock errors; a start that does not
  become running.

### 2.4 ObjC ownership and teardown (#19)

- Add `Drop` to `AVCaptureDevice`, `AVCaptureSession`,
  `AVCaptureDeviceInput`, `AVCaptureVideoDataOutput`, and
  `AVCaptureVideoCallback`; release the ObjC objects and
  `dispatch_release` the queue.
- `stop_stream`: `setSampleBufferDelegate:nil` before `stop`; remove output
  and input; stop; release.
- Retain the `Arc<Sender>` in the callback (store a cloned `Arc` in an ivar,
  release on dealloc) instead of `Arc::as_ptr` + `mem::forget`.
- Wrap every FFI entry point in `objc::rc::autoreleasepool`.
- Add a leak test: 100 open → format change → close cycles, RSS flat; an
  Instruments/`leaks` run is optional evidence.
- Risk: double-release. Audit ownership per wrapper before landing; keep this
  as its own commit and revert point.

### 2.5 Process and config safety (#18, #32)

- Add an advisory lock per config dir (a lock file with `flock`, or `fs2` if a
  dependency is acceptable); fail with a clear `config_in_use` error, or
  document that each client needs its own `--config-dir`.
- Create the captures directory lazily on the first `save: true`; a read-only
  config dir must not prevent `list_cameras` or settings reads.
- Tests: two processes; read-only config dir; first save creates the dir.

### 2.6 Optional selector guards (#6 — not proven)

- Add `respondsToSelector:` guards for `focus_manual`, `zoom_digital`,
  `exposure_target_bias`, and the `get_controls()` readers; return
  `not_exposed_by_backend` when absent.
- Read back each write (mode, lens position, zoom factor, bias) and report
  applied only if it changed within tolerance.
- Tests: a selector-presence probe per supported macOS; hardware write/read-back
  for each control.
- This is cheap hardening, not a rewrite; the crash is not demonstrated on the
  tested machine.

## 4. Phase 3 — Privacy and data handling (P1)

### 3.1 File permissions and retention (#8)

- Create capture files 0600 and the captures directory 0700 (Unix
  `OpenOptionsExt::mode` and `set_permissions`).
- Add retention: default 7 days / 500 files / 1 GB, pruned at startup and
  after each save; configurable by env/CLI if the owner wants a knob.
- Tests: mode bits; retention prunes the oldest; a read-only directory fails
  the capture, not the server.

### 3.2 Samples and history (#5) — gated

- Add `samples/*.png` to `.gitignore`; `git rm --cached` the three tracked
  images so future commits stop carrying them.
- History purge (`git filter-repo`/BFG) requires owner approval because it
  rewrites history; do it before any remote is added. Until then, the images
  remain in existing commits.
- Replace the fixture with a synthetic/non-person target; keep the README
  warning until the purge is done.
- Tests: `git ls-files samples` empty; the README no longer points at personal
  imagery.

### 3.3 Consent, audit, and egress (#10)

- Add an append-only JSONL audit log under the config dir (0600): timestamp,
  tool, camera, saved path, inline width. No image content.
- Add `inline: bool` (default true) to `capture_photo`; `save:false` stops the
  disk write, `inline:false` stops the image content. Document both.
- Document the prompt-injection risk and the client-as-trust-boundary model.
- A per-call confirmation UI is a product decision, not a bug fix; defer it
  (see §6).

### 3.4 Data minimization and bounds (#28, #29, #30, #31)

- `list_cameras`: return a truncated/hashed unique id for the model, keep the
  raw id local for resolution. Keep `file_path` absolute (the agent needs it)
  and document the username exposure; alternatively return `file_name` plus
  `capture_dir`.
- Tool descriptions: say that `get_camera_settings` and `open_camera` start
  the stream/LED.
- Swift/test temp frames: use the per-user temp dir, 0600, delete on exit.
- Caps: camera reference 256, control id 64, string value 1 KiB, fourcc 8;
  enforce in schema and `validate()`.
- Device dimensions: cap `w*h` (e.g., 8192×8192) before allocating; set
  `image::Limits` for MJPEG. This is hardening; the bomb is not proven.
- Tests: schema bounds; long strings rejected; temp cleanup.

## 5. Phase 4 — Tests, schema, maintainability (P1/P2)

### 4.1 Mock with real failure modes (#21)

- Give `MockBackend` a shared device state: controls persist across sessions,
  modes persist, and a two-slot FIFO carries timestamps.
- Add a `set_control` write counter and a `grab` queue.
- Tests: flush drains; stale frame rejected; locked device reports no
  convergence; unchanged control is not written; format mismatch.

### 4.2 CI coverage for the vendored patches (#21)

- Unit-test the pure-Rust parts: queue bound/drop/drain, lock flag, format/
  range tuple selection.
- Assert stdout purity: fail on any non-JSON line on the server's stdout; a
  tool run logs only to stderr.
- Make the warm test hermetic: `lock_exposure:false`, or pre-lock and restore;
  assert the documented 1 s first-capture delay separately.
- Keep the hardware suites `#[ignore]`; run them serially in the release
  checklist.

### 4.3 Error schema (#11)

- Give every tool an error envelope (`oneOf` success/error) or return errors
  as text content with `isError:true` and no `structuredContent`.
- Add a test that validates a `tool_error` payload against the declared
  schema.

### 4.4 Maintainability and toolchain (#37)

- Add `rust-version = "1.88"` and a README toolchain note.
- Remove `Registry::open`, `CaptureDir::root`, and the unused profile `format`
  field (or wire format persistence deliberately).
- `probe.swift`: print all devices or add `--all`.
  `capture.swift`: select by `mediaSubType` and frame-rate range, print the
  chosen format.
- Document the `Send` safety argument; add a hardware test that opens on one
  blocking thread and captures on another. Defer `objc2` (see §6).
- No action on the rejected localized-error finding or the rejected label
  example.

## 6. Owner decisions (gated)

1. **Git history purge for the samples.** Recommended: yes, before any remote;
   `git filter-repo` rewrites history. Until approved, only stop tracking.
2. **`save` default for the MCP surface.** Recommended: `false` for MCP (the
   model must opt in), `true` for the CLI; this is a behavior change.
3. **Consent model.** Recommended: audit log + docs, no per-call UI (MCP has
   no confirmation primitive); a menu-bar confirmation is a separate product.
4. **Retention values.** Recommended: 7 days / 500 files / 1 GB; expose env
   overrides only if needed.
5. **Unique id/path exposure.** Recommended: hash the unique id, keep the
   absolute path with a documented tradeoff.
6. **`objc2` migration.** Recommended: defer; keep `objc` + guards + Drop
   fixes. A full migration is a separate project with its own test matrix.

## 7. Verification matrix

| Layer | Checks |
|---|---|
| Unit | queue drain/stale, PTS age, format selection, control order, mock device state, schema bounds, error envelope |
| Hardware | 640x480/1280x720/1080p30/60, warm-after-idle freshness, cold lighting convergence, unplug/replug, interruption, 100-cycle leak, optional selector read-back |
| MCP stdio | six tools, handshake before enumeration, warm switching, settings round-trip, `iso` rejection, stdout purity, RSS |
| Privacy | 0600/0700, retention, audit log, `inline:false`, no `/tmp` residue |
| Release | `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test`, ignored suites serial, release smoke |

## 8. Commit and review strategy

- One commit per phase (or per sub-phase for the vendored changes); each
  commit carries its tests and a docs update.
- Keep `vendor/` changes separate from `src/` changes so a revert is clean.
- Run the hardware/stdio suites before each commit; paste the output in the
  commit message or the session.
- Do not push; the repository has no remote. History rewrite is gated.

## 9. Out of scope

- The rejected localized-error finding and the rejected label example.
- A full `objc2` migration (separate project).
- A consent UI/per-call confirmation (product decision).
- The 4K vs 1080p/1440p sharpness comparison (existing open item, not a bug).
- The multi-camera CNC decision loop (Phase 3 of the research, separate).
