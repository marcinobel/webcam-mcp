# Implementation plan — `webcam-mcp` in Rust

Date: 2026-12-09. Builds on `research-multicam-cnc-20261209.md` (landscape, gaps, hardware)
and `README.md` (proven macOS capture behavior + pitfalls). Status: **P1 implemented
2026-12-09; monitoring toolkit and native MP4 capture added 2026-12-10**. The P1
acceptance run covered the full test suite, three-camera 1080p captures, warm switching,
settings round-trip, and the MCP stdio handshake. Open items: see `README.md` under Status.
This document remains the design of record; §13 lists the deviations, upstream bugs, and
the one known warm-path limitation. Rev 2, same day: folded in a four-lens review
(solution design, contract, async/performance, security) – see §12 for the decisions that
changed.

> **Post-implementation note (2026-12-10).** The monitoring toolkit (`capture_many`,
> `capture_sequence`, `wait_for_change`, labels, capture history), frame-freshness
> enforcement, and native MP4 capture (`capture_video`, `extract_video_frames`, `video_info`)
> landed after this plan. The "video recording is a non-goal" decision in §1 and §12, and
> `record_video` in the P3 list, are superseded. CI (fmt/clippy/test, MSRV 1.89,
> cargo-deny) is also in place. The current tool surface and behavior are in `README.md`;
> §3 and §10 still describe the original six-tool surface, so use the README table for the
> current 15 tools. The rest of this document remains the design record.

## 1. Goals and non-goals

**Goals**
1. One self-contained Rust binary speaking MCP (stdio first) — trivially registerable in any
   MCP client, zero runtime dependencies (no ffmpeg/Python/Node).
2. **Multiple cameras** with stable identity and **agent-driven switching**: the agent names a
   camera per capture; warm sessions make switching fast.
3. **Capture with camera-parameter manipulation**: resolution/fps/pixel-format selection plus
   camera controls (focus, exposure, and whatever UVC controls the camera+backend actually
   expose), with honest capability reporting.
4. **Any camera, in principle**: a backend abstraction over `nokhwa` (native AVFoundation on
   macOS, V4L2 on Linux, MSMF on Windows). First targets: **EMEET S600** and the **MacBook
   built-in camera** (both on this machine today).

**Non-goals (v1)**
- Video recording (superseded 2026-12-10; see the post-implementation note), RTSP/IP
  cameras, industrial GenICam cameras (Basler/FLIR SDKs).
- Always-on monitoring daemon / decision loop (that's the Phase-3 agent work, separate).
- Image post-processing filters (brightness/contrast applied to output pixels) — deliberately
  NOT faked as "camera settings" (see §6).

## 2. Findings that shape the design (verified 2026-12-09)

| Fact | Source | Consequence |
|---|---|---|
| `nokhwa` 0.10.11: `CameraIndex::{Index, String}` (the string variant carries the unique ID), format enumeration + `set_camera_requset`/`set_resolution`/`set_frame_rate`/`set_frame_format`, `KnownCameraControl` API (`supported_camera_controls`, `camera_controls_string`, `set_camera_control`) | docs.rs/nokhwa | One crate covers capture + formats + controls on all 3 OSes |
| `nokhwa_initialize()` is required on macOS before enumeration/capture | docs.rs/nokhwa + research doc §9 | Startup path calls it first (§3); §10 step 1 exercises it |
| nokhwa's macOS backend ships as the separate `nokhwa-bindings-macos` crate (0.10.x layout) and **implements controls** (`camera_control(s)`, `set_camera_control` with device `lock()`/`unlock()`); format re-applied at `open_stream()`; the public `Camera` API exposes `camera_format()` + `refresh_camera_format()` (no `active_format()`) | docs.rs/nokhwa 0.10.11 + nokhwa-bindings-macos | macOS reads need no custom FFI; the bindings' write path is broken, so writes use local objc (§13). The drain/refresh-per-frame behavior lives in the bindings crate – verify in a P1 spike, never load-bearing in §7 |
| nokhwa has **no settle/warm-up logic**; `frame()` staleness behavior is unverified in the public API | docs.rs/nokhwa | Our own settle pipeline (ported from `capture.swift`) is required – differentiator vs every existing MCP |
| `Camera` is `!Send` **and** `!Sync` by default; `Send` exists only behind the `camera-sync-impl` feature | docs.rs/nokhwa 0.10.11 | The async execution model must be explicit (§5): enable `camera-sync-impl` (or confine to an owner thread) and never block tokio workers |
| `CameraInfo` identity = human name + index; unique-ID population is backend-dependent | docs.rs + nokhwa-bindings-macos | Identity resolution must probe and degrade gracefully (§5); day-1 P1 probe task |
| macOS AVFoundation on S600 class devices exposes only continuous-AF + AE/locked exposure through the Swift SDK; runtime `objc` selectors additionally write WB mode, zoom, focus-manual and exposure bias (§13). 4K = 30 fps; AF/AE needs ~1 s after format switch; exposure lock ~3.5 s later gives a stable still | this repo's `probe.swift`/`capture.swift`/README | Settle defaults + capability honesty (§6, §7) |
| `rmcp` 3.13.0 (manifest pin `3.12`, locked 3.13.0): official MCP SDK, tokio, `#[tool]` macros + schemars, spec 2026-07-28 (back-compat 2025-11-25). Transports are **separate features**: `transport-io` (stdio) and `transport-streamable-http-server` – neither is pulled by `server` or defaults | `Cargo.lock` (rmcp 3.13.0) | The dependency pin must name `transport-io` explicitly (§3); server layer is otherwise a solved problem |
| Existing MCPs (kmizu, 13rac1, pavel-kirienko, …) lack identity stability, warm sessions, settle, quality metadata, honest macOS control | research doc §6 | The gap this server fills |

## 3. Crate layout

Single crate at the repo root (Swift scripts, samples, docs stay untouched alongside):

```
webcam-mcp/
├── Cargo.toml              # bin+lib crate `webcam-mcp`
├── Cargo.lock              # committed – binary crate, deterministic builds
├── src/
│   ├── main.rs             # clap CLI: `serve` (default, stdio MCP), `cameras`, `capture`, `controls`, `set`
│   ├── server.rs           # rmcp #[tool_router]/#[tool_handler]; all six tools, outputSchema wiring
│   ├── tools/
│   │   ├── mod.rs
│   │   └── schema.rs       # input/output contract types, bounds + validation
│   ├── registry.rs         # named registry, identity resolution, settled warm-session cache
│   ├── backend/
│   │   ├── mod.rs          # traits, descriptor/capability types, ControlValue, single Error enum
│   │   ├── mock.rs         # trait-object fake camera (compiled into the lib for tests)
│   │   └── nokhwa.rs       # nokhwa + AVFoundation implementation (local `mod avf` writes)
│   ├── pipeline.rs         # settle/convergence, exposure lock, raw flush, fresh-frame grab
│   ├── imageio.rs          # full-res PNG, inline JPEG downscale, confined capture dir
│   └── profiles.rs         # persisted per-camera settings (JSON), re-applied on open
├── tests/
│   ├── avf_probe.rs        # AVFoundation format/rate probes (ignored)
│   ├── backend_hardware.rs # real-camera enumeration/format/grab (ignored)
│   └── mcp_stdio.rs        # end-to-end stdio JSON-RPC: handshake, warm switching, RSS (ignored)
└── (existing: capture.swift, probe.swift, diagnostics/, samples/, docs/, README.md)
```

Dependencies (semver ranges + committed `Cargo.lock` + `cargo audit` before each release –
rmcp minors move fast: 3.13.0 shipped 2026-12-09, the day of this revision):
`rmcp` (features: `server`, `macros`, `schemars`, **`transport-io`**; add
`transport-streamable-http-server` when the P2 `--http` flag lands), `tokio` (rt-multi-thread,
macros, time, sync), `nokhwa` (features: `input-native`, `camera-sync-impl` – verify `Send`
in the P1 spike; owner-thread confinement is the fallback if the feature proves unsound),
`clap` (derive), `serde`/`serde_json`, `image` (encode/resize), `thiserror`, `tracing` +
`tracing-subscriber` (to stderr — **never stdout**: stdout is the MCP stdio channel),
`directories` (config dir).

Startup calls `nokhwa_check()` first and requests permission via `nokhwa_initialize()` only
when unauthorized; skipping initialization fails macOS capture at runtime.

## 4. Backend abstraction

All methods are synchronous by design – tool handlers run them inside `spawn_blocking` per the
§5 execution model. No `#[async_trait]`, no async methods in the trait.

```rust
trait CameraBackend: Send + Sync {
    fn id(&self) -> &'static str;                               // "nokhwa-avf", "nokhwa-v4l2", …
    fn list(&self) -> Result<Vec<CameraDescriptor>>;            // raw enumeration
    fn capabilities(&self, d: &CameraDescriptor) -> Result<Capabilities>;
    fn open(&self, d: &CameraDescriptor, fmt: Option<&FormatRequest>)
        -> Result<Box<dyn CameraSession + Send>>;
}

trait CameraSession: Send {                                     // !Sync enforced by ownership
    fn active_format(&mut self) -> Result<ActiveFormat>;        // actual w×h, fps, fourcc
    fn controls(&self) -> Result<Vec<ControlDescriptor>>;       // id, label, type, range, current
    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()>;
    fn set_format(&mut self, f: &FormatRequest) -> Result<ActiveFormat>;
    fn format_satisfied(&mut self, f: &FormatRequest) -> Result<bool>; // default: compare active
    fn grab(&mut self) -> Result<Frame>;                        // RGB buffer + actual format
    fn flush(&mut self) -> Result<()>;                          // discard queued frames, no convert
    fn close(&mut self) -> Result<()>;
}
```

- `CameraDescriptor`: backend id, index, `unique_string: Option<String>`, human name.
- `Capabilities` / `ControlDescriptor`: per-control `{id, label, value_type,
  range: {min, max, step}, default, auto_supported, manual_supported, current}` — straight
  from `CameraControl`. Mode controls omit `default`; `current` is `true` only for auto (1)
  and continuous (2), while locked (0) and custom (3) are `false`.
- `ControlValue`: `enum { Bool(bool), Int(i64), Float(f64), Str(String) }` — schemars emits
  the tool input schema from it and the CLI parses `key=value` against the same type; it also
  determines which rejection codes can fire (`out_of_range` is meaningful only for numerics).
- `Frame.timestamp`: the vendored macOS bindings convert `Buffer::capture_timestamp()` to a
  wall-clock instant, so `Frame.timestamp` is the device PTS and freshness is enforced
  against it; `captured_at` remains the wrapper's decode time.
- **One error enum** in `backend/mod.rs`, mapped to MCP errors in `server.rs`:
  `not_found` (unknown camera reference), `not_supported_by_camera`, `not_exposed_by_backend`,
  `out_of_range`, `invalid_param`, `device_offline`, `device_busy`, `grab_timeout`,
  `stale_frame`, `frame_format_mismatch`, `tcc_denied`, `backend_error`. Every tool's
  rejections and failures use this single vocabulary (§6). An id the camera never reports is
  `not_supported_by_camera`; a reported but read-only control is `not_exposed_by_backend`.
- The nokhwa backend maps `KnownCameraControl` ⇄ tool-facing snake_case names
  (`brightness`, `contrast`, `saturation`, `sharpness`, `gain`, `exposure_auto`,
  `whitebalance_auto`, `focus_auto`, `focus_manual`, `zoom_digital`, …); exposure is the
  boolean `exposure_auto` (`false` = locked), not a separate `exposure_manual` id.
- A compile-time `assert_send::<NokhwaSession>()` in `backend/nokhwa.rs` pins the `Send`
  guarantee the registry relies on.
- **Local `mod avf`** (objc `msg_send`) implements the writes P1 needs; a fuller objc2
  AVFoundation backend remains the escape hatch if more controls are required.

## 5. Identity, registry, and the execution model

Resolution order for a camera reference given by the agent/CLI:
1. **Registry name** (`"emeet-smartcam-s600"`, `"macbook-pro-camera"`) — persisted mapping in
   `<config>/webcam-mcp/profiles.json` (name → backend + unique id + known formats/controls).
2. **Unique string** if the backend provides one (`CameraIndex::String` carries the unique
   ID; probed at startup — availability is backend-dependent, never assumed).
3. **Numeric index** — a bare integer is tried before the substring match so `"0"` cannot be
   shadowed by a name; indices are unstable across replug.
4. **Human-name substring match** (case-insensitive, e.g. "emeet") — unambiguous only; an
   ambiguous match is rejected with the candidate names.

- **Day-1 P1 task**: probe what nokhwa actually reports for identity on both target cameras
  (is the unique ID populated on macOS?). If empty, identity is carried by registry name +
  pinned profile, and the §9 acceptance criteria reflect that mechanism rather than assuming
  the unique-id branch.
- Startup: enumerate all backends, reconcile against the profile file. A known camera that is
  missing is reported `offline`; its profile is **not** silently rebound to whatever index the
  missing device's slot now holds (index drift is the classic multi-cam bug — the dock's USB
  topology on this machine makes it real).
- `list_cameras` returns registry name, status (`open`/`closed`/`offline`), identity fields,
  and a capabilities digest — the agent's entry point.

**Execution model (decided).** nokhwa `Camera` is blocking, `!Send`/`!Sync` by default. v1:
enable `camera-sync-impl`, run **every** `CameraSession` call inside `tokio::task::spawn_blocking`
(one blocking task per capture, owning the session for its duration), and pin `Send` with the
§4 compile-time assertion. Owner-thread-per-session with channel ownership (the tokio-preferred
pattern) is the noted upgrade if the feature proves unsound, and actor-per-camera remains the
scale path.

**Registry lock protocol.** Warm-session cache: opened sessions kept behind a
`std::sync::Mutex<State>`. The lock is held **only for map mutations** – never across
settle/grab/await. A capture **takes its `SessionEntry` out of the map** for its duration
(which also enforces at most one in-flight capture per camera) and re-inserts or removes it on
the completion/error paths (unplug mid-capture included). A shared `Reservation` (an `Arc`
held by both the async caller and the blocking task) releases the `busy` entry and global
in-flight slot when the blocking task really finishes, so a dropped future or a panicking task
cannot wedge a camera. Close and LRU eviction take the same reservation and hold it until the
device handle is closed. Concurrency bound: one in-flight capture per camera via the take-out
rule, plus a small global cap (4) with excess rejected as `device_busy`. LRU cap on warm
sessions (4, implemented in P1). Auto-open on first reference ("open-on-demand") so the agent
never has to manage lifecycle explicitly; `open_camera`/`close_camera` exist for explicit
warm-up and teardown.

**Transient failures (implemented).** Only `device_offline`, `tcc_denied`, and `device_busy`
close the session. A `grab_timeout`, `stale_frame`, backend hiccup, or rejected control keeps
the warm handle, flushes queued frames, and re-inserts it **unsettled** so the next capture
re-settles without reopening the device.

**Settled state (implemented).** `SessionEntry` carries a `settled` flag. A session opened by
a settings read is *open* but not converged, so it must not take the warm capture path; only
the settle pipeline or `open_camera`'s pre-warm marks it settled. A real change to a
focus/exposure/zoom/WB control clears it (resending the current value does not). The cleared
bit is written in the same critical section that reinserts the session, so a concurrent
capture cannot observe the old settled state. The `warm` returned by `capture`/`open_camera`
therefore means "open **and** settled".

## 6. Tool surface (MCP)

Every tool declares an `outputSchema` and returns `structuredContent` (machine-readable) with
a mirrored JSON text block for back-compat; `capture_photo` additionally returns an inline
`ImageContent`. The camera reference parameter is named **`camera`** in every tool and follows
the §5 resolution order. All rejections use the single error enum (§4).

### `list_cameras`
→ `{cameras: [{name, human_name, backend, unique_string, index, status, formats_top:
[{w,h,fps,fourcc}], controls_supported: [ids], capabilities_error?, notes}]}` — `formats_top`
= all supported formats sorted by pixel count descending (cap 8), produced in the
descriptor→tool mapping, not per backend, so lists stay comparable across backends. When the
capability probe fails, `capabilities_error` carries the reason and the empty lists mean
"unknown", not "none". The probe cache is refreshed after 30 s.

### `open_camera(camera, format?, settle_ms?)`
→ `{name, actual_format, settle_ms_used, warm, controls_current}` — pre-warms a session
(format + settle) without capturing. `warm` is true when an already-open, settled session was
reused.

### `capture_photo` — the core tool
Params: `camera` (name/id; required — this is the switching mechanism),
`format?` (`{width, height, fps?, fourcc?}`), `controls?` (map of id→value, cap 32 entries,
applied before settle), `persist_controls?` (bool, default false → write to profile),
`lock_exposure?` (bool, default **true** for stills), `settle_ms?` (default 4500, bounds
[0, 30000]), `max_inline_width?` (default 1280, bounds [64, 3840]), `save?` (bool, default
true). **No `dir?` parameter**: full-res writes are confined to `<config>/captures` (a
model-supplied path was an arbitrary-write surface; the CLI keeps `--out` for shell use).
Out-of-bounds params are rejected with `invalid_param` at the schema boundary, before the
settle pipeline runs.
Flow (canonical order – controls go in **before** settle so §7's convergence window covers
them): resolve → open-on-demand → apply format (if changed) → value controls (bias, zoom,
manual focus, brightness, ...) → mode flags (auto focus/exposure/WB) → settle pipeline (§7) →
exposure lock → post-lock delay → grab fresh frame → encode (outside any lock) → release/keep
session. An unchanged control is reported as applied but not written, so it cannot invalidate
warmth; any effective focus/exposure/zoom/WB change forces a re-settle (§7).
Result:
- `ImageContent` (JPEG, downscaled to `max_inline_width`, q≈85) — what the model sees;
- text block: `{camera, file_path, saved, actual_width, actual_height, fourcc, fps,
  fps_estimated, settle_ms_used, warm, exposure_locked, exposure_lock_reason,
  controls_applied: [ids], controls_rejected: [{id, code}], apply_errors: [{id, code,
  message}], inline_width, timestamp, source: "nokhwa-avf"}` — **quality metadata** so the
  agent knows the provenance of what it sees (research gap #4). `fps_estimated` is true when
  the device duration could not be read; `apply_errors` are persisted controls rejected when
  the session opened. `controls_rejected` codes come from the §4 enum. `file_path` is
  absolute when `save` is true and `null` otherwise; see §12 privacy.

### `get_camera_settings(camera)`
→ `{name, status, active_format, controls: [ControlDescriptor], unsupported: [{requested_id,
reason}], profile_persisted: {...}}` — `ControlDescriptor` is the §4 type (`id`, `label`,
`value_type`, `range {min,max,step}`, `default`, `auto_supported`, `manual_supported`,
`current`); `unsupported` reasons use the §4 enum.

### `set_camera_settings(camera, controls: {id: value}, persist?)`
→ `{applied: [{id, old, new}], rejected: [{id, code, message}]}` — same enum; `not_found`
means an unknown **camera** reference, the control-level codes are
`not_supported_by_camera`, `not_exposed_by_backend`, `out_of_range`.
**No silent emulation**: if the hardware/backend doesn't expose a control, it is rejected with
a reason, never faked with an output filter (kmizu's failure mode). Post-processing filters may
return later as a separate, explicitly-labeled `image_adjust` tool.

### `close_camera(camera)`
→ `{name, closed, was_warm}` — idempotent: closing a camera with no session succeeds with
`was_warm: false`.

- Persistence: `persist_controls` (capture) and `persist` (set_camera_settings) both write
  `profiles.json` via the same path and persist **applied** values only (never rejected ones).
- Rate limiting: the §5 in-flight rules bound `capture_photo`; excess concurrent requests get
  `device_busy`.

### CLI subcommands (same binary, for shell use and debugging)
- `webcam-mcp` / `webcam-mcp serve` — stdio MCP server (default).
- `webcam-mcp cameras` — human-readable list (identity + capabilities).
- `webcam-mcp capture <camera> [--format 1920x1080] [--out f.png] [--no-lock-exposure] [--settle 4500]`
- `webcam-mcp controls <camera>` / `webcam-mcp set <camera> focus_auto=1 …`
- `--config-dir <dir>` is global (isolates profiles + captures).

## 7. Settle / convergence pipeline (the differentiator)

Ported and parameterized from `capture.swift`'s proven timings (+1 s format switch & AF/AE
start, +4.5 s exposure lock, +5.5 s grab).

**Cold path** (after open or format change):
1. **Re-enter auto, then converge**: set continuous AF/AE (and WB unless the request or
   persisted profile pins it) before the discard loop, so a session that still carries the
   previous shot's exposure lock can converge. Discard frames until `settle_ms` elapsed
   (default **4500 ms** — covers session start, AF/AE convergence, and the proven +4.5 s lock
   point; the earlier 1500 ms default contradicted this section's own evidence). The vendored
   queue holds one frame, so one raw `flush()` empties it; a backend-provided PTS is checked
   against `max_frame_age` and a stale frame is rejected (`stale_frame`), not returned.
2. **Exposure lock** (default on for stills): set exposure mode locked where supported
   (macOS: `exposureMode = .locked`) so AE cannot drift between converge and grab; report
   `exposure_locked: true/false` + reason if unsupported. A cold capture that does not ask
   for a lock but finds the camera still locked reports
   `"already locked; no auto convergence"`.
3. **Post-lock delay**: wait `lock_delay_ms` (default **1000 ms**) so AE settles into the lock
   before the shot — the proven recipe leaves ~1 s between lock and grab.
4. **Grab**: up to 3 attempts (initial + 2 retries) on empty/stale buffer. The timeout is a
   **cooperative deadline** checked before the flush, after the flush, and before every grab
   inside the blocking task (~5 s remaining budget): a slow flush consumes the same budget
   instead of buying a second one. A single stuck `frame()` call is not cancellable
   (`spawn_blocking` tasks cannot be aborted), so worst case overshoots by one frame read —
   covered by the §10 unplug test, and reported as `grab_timeout` rather than pretended to be
   hard.

**Warm path** (session **settled**, format unchanged, no effective focus/exposure/zoom/WB
control change): skip the step-1 discard loop and keep the existing exposure lock. The
vendored queue holds one frame, so one raw `flush()` empties it; one converted `grab()`
returns the next delivered frame. Its PTS age is checked against `max_frame_age` (500 ms)
and a stale frame is retried, then rejected with `stale_frame`. `settle_ms_used` reports the
flush + grab actually spent (~75–110 ms at 1080p), which is what makes Goal 2's fast
switching measurable. A session opened by a settings read is not settled and takes the cold
path; see §5. `open_camera` pre-warm re-enters auto modes to converge, then restores the
modes it found, so a prior exposure lock stays locked and the next warm capture does not pay
the post-lock delay.

Every capture reports `settle_ms_used`, whether lock applied, and the actual delivered format
(the device is the source of truth — `capture.swift` proved sessions reset `activeFormat`).

## 8. Registration ("easy to register and use")

- **Build**: `cargo build --release` → `target/release/webcam-mcp` (single static-ish binary;
  links system AVFoundation/V4L2/MediaFoundation — no ffmpeg, no interpreter).
- **Qwen Code**: `qwen mcp add webcam /abs/path/to/webcam-mcp/target/release/webcam-mcp`
  (documented signature `qwen mcp add [options] <name> <commandOrUrl> [args...]`; or the
  `mcpServers` block in `~/.qwen/settings.json` — that edit needs explicit user confirmation
  per global QWEN.md).
- **Any stdio MCP client** (Claude Desktop etc.):
  `{"mcpServers": {"webcam": {"command": "/abs/path/to/webcam-mcp/target/release/webcam-mcp"}}}`.
- **Expected latency**: cold capture ≈ 5–7 s (S600 ~5.5 s; built-in ~4.6 s because exposure
  lock is unsupported); warm same-format ≈ 0.2–0.5 s when exposure is already locked (add
  `lock_delay_ms` when it is not), including encode. Clients with short tool timeouts should
  raise them or pre-warm via `open_camera` — warm sessions are the mitigation, stated
  dependency and all.
- **macOS TCC**: the Camera prompt is attributed to the **responsible process** — the launching
  client app for a GUI launch, the terminal for a shell launch; a headless/daemon launch may
  surface no prompt at all (verify empirically in P1; Apple's TCC docs were unreachable at plan
  time). On denial, `capture_photo` returns a structured `tcc_denied` error — the server never
  crashes and never blocks the stdio loop. Document the `tccutil reset Camera` troubleshooting
  note in README (the Swift scripts already live with this).
- README section with copy-paste registration for Qwen Code + Claude Desktop + MCP Inspector,
  plus the CLI examples.

## 9. Phases and acceptance criteria

**P1 — MVP on macOS (this machine)**
Scaffold (clap/rmcp/tokio/tracing) with `nokhwa_initialize()` at startup, nokhwa backend +
traits + §5 execution model (`camera-sync-impl` + `spawn_blocking` + `Send` assertion, or the
owner-thread fallback), registry + identity probing (day-1 probe on both cameras), single error
enum, tools `list_cameras`/`open_camera`/`close_camera`/`capture_photo`/`get_camera_settings`/
`set_camera_settings` with `outputSchema`/`structuredContent`, settle pipeline (§7 defaults),
image io (full-res file + inline downscale, triangle filter), TCC denial handling, CLI
subcommands, README registration docs.
*Acceptance*: built-in camera and both S600s listed with stable identity (unique ID or
name+profile, per the day-1 probe); `capture_photo` returns inline image + full-res file +
metadata; captures at the formats `probe.swift` reports on this machine (1080p/4K on S600;
1440p only if the device actually exposes it) report actual format; control probe round-trip on
S600 (whatever it exposes) with honest rejections from the single enum; unplug mid-session →
structured `device_offline`; **TCC denied → structured `tcc_denied` with the server still
alive**; 4K vs 1080p settle CPU/latency measured on the M5 (the settle discard loop decodes
~45 4K frames per cold capture – if material, settle at the delivery format); works from Qwen
Code after `qwen mcp add`.

**P2 — quality and robustness**
Settings profiles (done in P1), warm-session LRU (done in P1), idle auto-close,
frame-freshness validation (real timestamp where a backend provides one, elapsed-time
heuristic otherwise), error taxonomy polish (`device_busy`, format-unsupported cases),
`--http` Streamable HTTP transport flag — **binds 127.0.0.1 by default, auth (token/mTLS)
required for any non-loopback bind, per-invocation rate limiting, README documents the exposure
change from stdio** — capture-dir retention/rotation (a privacy control, not just disk
hygiene).
*Acceptance*: two cameras kept warm and alternated capture-to-capture — warm captures add no
open/settle cost beyond grab+encode (measured; target sub-second overhead); profiles survive
reboot and replug (name→unique-id rebind where the backend provides a unique id, else
name+profile rebind).

**P3 — breadth and hardening**
Linux (V4L2) + Windows (MSMF) validation on real hardware, CI (now in place:
fmt/clippy/test, MSRV, cargo-deny; see `CONTRIBUTING.md`), cross-compile checks, expand
mock-backend coverage, optional: raw-MJPEG grab path for 4K latency, `image_adjust`
post-processing tool (labeled), `capture_video` (the planned `record_video`, implemented
2026-12-10), objc2-AVF backend if probing showed gaps.
*Acceptance*: same binary + same tools work on Linux with a UVC cam; CI green.

## 10. Verification (end-to-end, on this machine)

1. `cargo build --release && target/release/webcam-mcp cameras` (exercises `nokhwa_initialize()`
   + enumeration) → expect the MacBook Pro built-in camera + two EMEET S600s with distinct
   identity + capabilities.
2. `target/release/webcam-mcp capture emeet-smartcam-s600 --format 1920x1080 --out /tmp/s600-1080.png`
   and `target/release/webcam-mcp capture emeet-smartcam-s600 --format 3840x2160 --out /tmp/s600-4k.png`
   at **default settle** (this doubles as the settle-default sanity check) → metadata shows
   actual dims/fourcc; **this also finally runs the pending sharpness comparison** (point at a
   textured target — no people — then 1:1 crops via `magick`; 1440p only if
   `webcam-mcp cameras` lists it. See `docs/handoff-20261209-143150.md`).
3. MCP Inspector: `npx @modelcontextprotocol/inspector target/release/webcam-mcp` → exercise
   all six tools, including a control set/get round-trip and an unsupported-control rejection.
4. Register in Qwen Code (`qwen mcp add webcam /abs/path/to/webcam-mcp/target/release/webcam-mcp`),
   then in a fresh session call `list_cameras` + `capture_photo` on each camera and confirm
   inline image + metadata.
5. Switch test: `capture_photo` on built-in, then each S600, then built-in again — confirm each
   returns the right camera's actual format (built-in ≠ 4K) and warm reuse (no re-open logs).
6. Unplug test: disconnect one S600 mid-session → `capture_photo emeet-smartcam-s600` returns
   structured `device_offline`; `list_cameras` shows it offline without binding its name to
   another index.
7. TCC denial test: revoke Camera permission for the launching context (System Settings →
   Privacy & Security → Camera, or `tccutil reset Camera` then deny) → `capture_photo` returns
   structured `tcc_denied`; `list_cameras` still works; the server process stays alive.

## 11. Risks and mitigations

| Risk | Mitigation |
|---|---|
| nokhwa's macOS control coverage (via `nokhwa-bindings-macos`) may miss AVFoundation-level controls (focus/exposure *modes* vs UVC PU controls) | Runtime capability probing + honest rejections; README already documents the exact macOS control surface; objc2-AVF backend as P3 escape hatch |
| `Camera` is `!Send`/`!Sync` by default (`Send` behind `camera-sync-impl`) | Enable the feature (P1 spike verifies) + compile-time `Send` assertion; owner-thread confinement fallback; mock-backend tests cover the take-out protocol |
| Blocking camera I/O stalling tokio workers / the stdio channel | Every session call runs in `spawn_blocking`; one in-flight capture per camera + global cap (§5); registry lock never held across I/O |
| rmcp 3.x is moving fast (3.13.0 shipped 2026-12-09, the day of this revision) | Semver range + committed `Cargo.lock` + `cargo audit` in CI; isolate all rmcp types in `server.rs`/`tools/` |
| TCC permission quirks for a client-launched binary | Denial handling specified in P1 (`tcc_denied`, server stays alive); responsible-process attribution documented; tested early (verification steps 4/7) |
| 4K MJPEG decode latency via nokhwa `frame()` | Fine for stills in v1, but the settle discard loop decodes ~45 4K frames per cold capture — measure 4K vs 1080p settle in P1; raw-MJPEG path in P3 if material |
| Index drift on this dock's USB topology | Identity resolution order (§5) + profiles; never rebind by index alone |
| stdout pollution breaking MCP stdio | `tracing` to stderr only; assert in tests |

## 12. Decisions taken (defaults; override anytime)

- Transport: **stdio** first; Streamable HTTP as a P2 flag with the auth/bind/rate-limit spec
  in §9. Both are explicit rmcp features – the P1 pin includes `transport-io` (rev 2: the
  original pin omitted it, so the documented stdio server could not be assembled as written).
- Execution model: **`camera-sync-impl` + `spawn_blocking`** with the take-out registry
  protocol (§5); owner-thread/actor-per-camera is the upgrade path (rev 2: was unspecified).
- Capture output: full-res file (PNG default) + inline JPEG downscaled to **1280 px** with a
  **triangle** resize filter; writes confined to `<config>/captures` — no model-supplied `dir?`
  parameter (rev 2: removed after the security review).
- `lock_exposure` **default on** for stills; `settle_ms` default **4500** + `lock_delay_ms`
  **1000** — the proven `capture.swift` shape (rev 2: the earlier 1500 ms default contradicted
  the plan's own measured evidence).
- Contract: every tool gets `outputSchema` + `structuredContent`; one error enum; `camera` as
  the parameter name everywhere (rev 2).
- Privacy: captured imagery is **sensitive** – it egresses server → MCP client → model provider
  and persists to `<config>/captures` by default (`save?` is the opt-out). No telemetry. The
  local machine is the trust boundary; retention/rotation is a P2 item (rev 2).
- No video recording in v1 (superseded 2026-12-10; see the post-implementation note); no
  post-processing filters presented as camera settings.
- Binary name: `webcam-mcp`.

## 13. Deviations and upstream bugs found during implementation (2026-12-09)

The P1 implementation exposed four nokhwa 0.10.11 / nokhwa-bindings-macos 0.2.4 defects that
changed the design, plus one implementation limitation that remains:

- **Format enumeration is broken on macOS.** The AVFoundation adapter inverts the fourcc
  filter in `compatible_list_by_resolution`, so `compatible_camera_formats()` is empty and
  `Camera::set_camera_requset` cannot work. `src/backend/nokhwa.rs` reads formats from
  `nokhwa-bindings-macos::AVCaptureDevice::supported_formats()` and opens with
  `RequestedFormatType::Exact`. This adds `nokhwa-bindings-macos` as a direct dependency,
  contradicting §2's "macOS needs no custom FFI" — accepted.
- **Control writes are broken and dangerous.** `set_control` sends getter selectors
  (`exposureMode:` instead of `setExposureMode:`), never locks the device, and its `unlock()`
  is a no-op. The resulting Objective-C exception aborts the process on modern Rust. All
  writes we expose go through the local `mod avf` (objc `msg_send`): correct selectors,
  `lockForConfiguration`/`unlockForConfiguration` pairing, range checks before calls that
  could raise, a `respondsToSelector:` guard before every optional setter/reader
  (`not_exposed_by_backend` when absent), and a read-back of the mode/lens position/zoom/
  bias after each write (applied only when the device reports the new value within
  tolerance). `get_controls` likewise probes each group before reading it, so a camera that
  omits part of the API cannot abort the server. `objc` is a direct dependency on macOS.
- **The frame queue is unbounded.** A warm session accumulates 1080p frames at ~130 MB/s
  while idle, i.e. gigabytes per minute. `nokhwa` and `nokhwa-bindings-macos` are vendored
  with a one-slot queue and a non-blocking send (`vendor/README.md`); an idle-RSS regression
  test guards it. The one-slot flush before every grab empties the queue, so the next frame
  is newly delivered.
- **The session preset overrides the requested format.** `AVCaptureSession` applies its
  default preset (1080p) at `commitConfiguration`, silently undoing an `activeFormat` set
  before the session starts — every capture came back 1920x1080 even for a 640x480 request,
  and `open_stream`'s pre-open `refresh_camera_format()` also discarded the request. The
  vendored `open_stream` now applies the format after `start()` (the proven `capture.swift`
  recipe). `choose_format` scores aspect ratio first, then area (smallest covering format,
  else largest below), and rejects a request with no candidate within 10% aspect tolerance.
  The vendored `set_all_locked` matches resolution + FourCC + frame-rate range as one tuple,
  sets the exact requested rate, and `set_format` verifies the applied FourCC and restores
  the previous format if the rebuild fails. `active_format()` reads the device, so responses state what actually runs; the
  reported `fps` comes from `activeVideoMinFrameDuration`, not the advertised range maximum.

- **ObjC ownership and the macOS main run loop.** `nokhwa-bindings-macos` had no `Drop`
  impls and stored the frame sender as a borrowed `Arc` pointer; AVFoundation autoreleased
  internal references to the input/output into a nonexistent pool, and every closed session
  waited for a main-run-loop turn that a stdio server never performs. The vendored crates
  now release every `alloc`/`init`/`new` +1, keep a strong `Arc<Sender>` in the delegate
  (dropped in `dealloc`), drain the serial delegate queue with a `dispatch_sync_f` barrier
  before releasing it, and wrap the FFI entry points in autorelease pools. `src/main.rs`
  pumps one non-blocking main-run-loop turn every 100 ms from the tokio root future. The
  100-cycle open/format/close test keeps RSS flat (36 → 37 MB for the stdio server; see
  `vendor/README.md` and `tests/mcp_stdio.rs`).

- **Test surface and `Send`.** `MockBackend` persists control values and a two-slot frame
  FIFO across sessions and counts successful writes; a hardware test opens on one blocking
  thread and captures on another. `nokhwa::Camera`'s `Send` (via `camera-sync-impl`) is
  sound because the registry owns each session box and runs one operation at a time under
  the per-camera reservation — the marker is not a licence for concurrent calls.

- **Warm-path freshness is guaranteed within the configured budget (resolved).** The vendored
  capture queue is one slot, so `CameraSession::flush()` empties it with one raw read and the
  next `grab()` returns a newly delivered frame. The vendored bindings convert
  `Buffer::capture_timestamp()` to a wall-clock instant; the pipeline rejects a frame older
  than `SettleConfig::max_frame_age` (500 ms, measured USB delivery latency is ~130–200 ms)
  with the stable `stale_frame` code after a small retry budget. `capture_photo` also reports
  `frame_age_ms` so a client can see the freshness of a successful shot.

Wire-shape deviations from the original §6 sketch, kept because they are simpler for clients:
`status` serializes lowercase (`open`/`closed`/`offline`); `capture_photo.controls_applied` is
a list of ids; `set_camera_settings` returns `applied: [{id, old, new}]` and
`rejected: [{id, code, message}]`; `ControlDescriptor.range` is `{min, max, step}`;
`open_camera` adds `warm`; `capture_photo` adds `saved`, `fps` and `warm`, and `file_path` is
`null` when `save` is false. `capture_photo.persist_controls` persists applied values through
the same path as `set_camera_settings`. TCC denial keeps the server alive: `list_cameras`
returns `tcc_denied` and every resolve also returns it, instead of exiting.