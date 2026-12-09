# Implementation plan — `webcam-mcp` in Rust

Date: 2026-12-09. Builds on `research-multicam-cnc-20261209.md` (landscape, gaps, hardware)
and `README.md` (proven macOS capture behavior + pitfalls). Status: plan — not yet implemented.
Rev 2, same day: folded in a four-lens review (solution design, contract, async/performance,
security) – see §12 for the decisions that changed.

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
- Video recording, RTSP/IP cameras, industrial GenICam cameras (Basler/FLIR SDKs).
- Always-on monitoring daemon / decision loop (that's the Phase-3 agent work, separate).
- Image post-processing filters (brightness/contrast applied to output pixels) — deliberately
  NOT faked as "camera settings" (see §6).

## 2. Findings that shape the design (verified 2026-12-09)

| Fact | Source | Consequence |
|---|---|---|
| `nokhwa` 0.10.11: `CameraIndex::{Index, UniqueString}`, format enumeration + `set_camera_requset`/`set_resolution`/`set_frame_rate`/`set_frame_format`, `KnownCameraControl` API (`supported_camera_controls`, `camera_controls_string`, `set_camera_control`) | docs.rs/nokhwa | One crate covers capture + formats + controls on all 3 OSes |
| `nokhwa_initialize()` is required on macOS before enumeration/capture | docs.rs/nokhwa + research doc §9 | Startup path calls it first (§3); §10 step 1 exercises it |
| nokhwa's macOS backend ships as the separate `nokhwa-bindings-macos` crate (0.10.x layout) and **implements controls** (`camera_control(s)`, `set_camera_control` with device `lock()`/`unlock()`); format re-applied at `open_stream()`; the public `Camera` API exposes `camera_format()` + `refresh_camera_format()` (no `active_format()`) | docs.rs/nokhwa 0.10.11 + nokhwa-bindings-macos | macOS needs no custom FFI for v1; the drain/refresh-per-frame behavior lives in the bindings crate – verify in a P1 spike, never load-bearing in §7 |
| nokhwa has **no settle/warm-up logic**; `frame()` staleness behavior is unverified in the public API | docs.rs/nokhwa | Our own settle pipeline (ported from `capture.swift`) is required – differentiator vs every existing MCP |
| `Camera` is `!Send` **and** `!Sync` by default; `Send` exists only behind the `camera-sync-impl` feature | docs.rs/nokhwa 0.10.11 | The async execution model must be explicit (§5): enable `camera-sync-impl` (or confine to an owner thread) and never block tokio workers |
| `CameraInfo` identity = human name + index; UniqueString population is backend-dependent | docs.rs + nokhwa-bindings-macos | Identity resolution must probe and degrade gracefully (§5); day-1 P1 probe task |
| macOS AVFoundation on S600 class devices exposes only continuous-AF + AE/locked exposure + formats; 4K = 30fps YUV420 only; AF/AE needs ~1 s after format switch; exposure lock ~3.5 s later gives a stable still | this repo's `probe.swift`/`capture.swift`/README | Settle defaults + capability honesty (§6, §7) |
| `rmcp` 3.12.x: official MCP SDK, tokio, `#[tool]` macros + schemars, spec 2026-07-28 (back-compat 2025-11-25). Transports are **separate features**: `transport-io` (stdio) and `transport-streamable-http-server` – neither is pulled by `server` or defaults | crates.io feature metadata (rmcp 3.12.1, fetched 2026-12-09) | The dependency pin must name `transport-io` explicitly (§3); server layer is otherwise a solved problem |
| Existing MCPs (kmizu, 13rac1, pavel-kirienko, …) lack identity stability, warm sessions, settle, quality metadata, honest macOS control | research doc §6 | The gap this server fills |

## 3. Crate layout

Single crate at the repo root (Swift scripts, samples, docs stay untouched alongside):

```
webcam-mcp/
├── Cargo.toml              # bin+lib crate `webcam-mcp`
├── Cargo.lock              # committed – binary crate, deterministic builds
├── src/
│   ├── main.rs             # clap CLI: `serve` (default, stdio MCP), `cameras`, `capture`, `controls`
│   ├── server.rs           # rmcp #[tool_router]/#[tool_handler] + ServerHandler wiring, tool
│   │                       # registration, error→MCP error mapping
│   ├── tools/
│   │   ├── cameras.rs      # list_cameras, open_camera, close_camera
│   │   ├── capture.rs      # capture_photo
│   │   └── settings.rs     # get_camera_settings, set_camera_settings
│   ├── registry.rs         # named camera registry, identity resolution, warm-session cache
│   ├── backend/
│   │   ├── mod.rs          # CameraBackend/CameraSession traits, descriptor + capability types,
│   │   │                   # ControlValue, the single Error enum
│   │   └── nokhwa.rs       # nokhwa implementation (all platforms)
│   ├── pipeline.rs         # settle/convergence, exposure lock, fresh-frame grab, retries
│   ├── imageio.rs          # full-res encode, inline downscale, metadata block
│   └── profiles.rs         # persisted per-camera settings (JSON), re-applied on open
├── tests/
│   ├── mock_backend.rs     # trait-object fake camera for unit/integration tests
│   └── tools_test.rs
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

Startup calls `nokhwa_initialize()` before any enumeration (plus `nokhwa_check()` behind a
diagnostic flag); skipping it fails macOS capture at runtime.

## 4. Backend abstraction

All methods are synchronous by design – tool handlers run them inside `spawn_blocking` per the
§5 execution model. No `#[async_trait]`, no async methods in the trait.

```rust
trait CameraBackend: Send + Sync {
    fn id(&self) -> BackendId;                                  // "nokhwa-avf", "nokhwa-v4l2", …
    fn list(&self) -> Result<Vec<CameraDescriptor>>;            // raw enumeration
    fn capabilities(&self, d: &CameraDescriptor) -> Result<Capabilities>;
    fn open(&self, d: &CameraDescriptor, fmt: Option<FormatRequest>)
        -> Result<Box<dyn CameraSession + Send>>;
}

trait CameraSession: Send {                                     // !Sync enforced by ownership
    fn active_format(&self) -> ActiveFormat;                    // actual w×h, fps, fourcc
    fn controls(&self) -> Result<Vec<ControlState>>;            // id, name, value, range, auto?, supported?
    fn set_control(&mut self, c: ControlId, v: ControlValue) -> Result<()>;
    fn set_format(&mut self, f: &FormatRequest) -> Result<ActiveFormat>;
    fn grab(&mut self) -> Result<Frame>;                         // RGB buffer + actual format +
                                                                 // optional timestamp
    fn close(self: Box<Self>) -> Result<()>;
}
```

- `CameraDescriptor`: backend id, index, `unique_string: Option<String>`, human name,
  capabilities summary (max res, control names).
- `Capabilities` / `ControlState`: per-control `{id, label, min, max, step, default,
  auto_supported, manual_supported, current}` — straight from `CameraControl`.
- `ControlValue`: `enum { Bool(bool), Int(i64), Float(f64), Str(String) }` — schemars emits
  the tool input schema from it and the CLI parses `key=value` against the same type; it also
  determines which rejection codes can fire (`out_of_range` is meaningful only for numerics).
- `Frame.timestamp`: nokhwa's `Buffer` documents no PTS/timestamp field, so freshness is
  elapsed-time + frame-count based by default and upgrades to a real timestamp only where a
  backend provides one (P1 spike decides; P2 acceptance says "where available").
- **One error enum** in `backend/mod.rs`, mapped to MCP errors in `server.rs`:
  `not_found` (unknown camera reference), `not_supported_by_camera`, `not_exposed_by_backend`,
  `out_of_range`, `invalid_param`, `device_offline`, `device_busy`, `grab_timeout`,
  `tcc_denied`. Every tool's rejections and failures use this single vocabulary (§6).
- The nokhwa backend maps `KnownCameraControl` ⇄ tool-facing snake_case names
  (`brightness`, `contrast`, `saturation`, `sharpness`, `gain`, `exposure_auto`,
  `exposure_manual`, `whitebalance_auto`, `focus_auto`, `focus_manual`, `zoom_digital`, …).
- A compile-time `assert_send::<NokhwaSession>()` in `backend/nokhwa.rs` pins the `Send`
  guarantee the registry relies on.
- **Future `avf.rs` backend** (objc2 AVFoundation, a port of `capture.swift`) only if probing
  shows nokhwa's macOS bindings miss controls we need (e.g. `AVCaptureDevice.focusMode` /
  `exposureMode` semantics beyond UVC PU). Kept as a documented escape hatch, not v1.

## 5. Identity, registry, and the execution model

Resolution order for a camera reference given by the agent/CLI:
1. **Registry name** (`"s600"`, `"built-in"`) — persisted mapping in
   `<config>/webcam-mcp/profiles.json` (name → backend + unique id + known formats/controls).
2. **Unique string / backend id** if the backend provides one (`CameraIndex::UniqueString`;
   probed at startup — availability is backend-dependent, never assumed).
3. **Human-name substring match** (case-insensitive, e.g. "emeet") — unambiguous only.
4. **Index** — last resort, flagged as unstable in the response.

- **Day-1 P1 task**: probe what nokhwa actually reports for identity on both target cameras
  (is `UniqueString` populated on macOS?). If empty, identity is carried by registry name +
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

**Registry lock protocol.** Warm-session cache: opened sessions kept in a
`tokio::sync::Mutex<HashMap<Name, SessionEntry>>`. The lock is held **only for map mutations**
– never across settle/grab/await. A capture **takes its `SessionEntry` out of the map** for its
duration (which also enforces at most one in-flight capture per camera) and re-inserts or
removes it on the completion/error paths (unplug mid-capture included). Concurrency bound:
one in-flight capture per camera via the take-out rule, plus a small global cap (4) with
excess rejected as `device_busy`. LRU cap on warm sessions (e.g. 4) in P2. Auto-open on first
reference ("open-on-demand") so the agent never has to manage lifecycle explicitly;
`open_camera`/`close_camera` exist for explicit warm-up and teardown.

## 6. Tool surface (MCP)

Every tool declares an `outputSchema` and returns `structuredContent` (machine-readable) with
a mirrored JSON text block for back-compat; `capture_photo` additionally returns an inline
`ImageContent`. The camera reference parameter is named **`camera`** in every tool and follows
the §5 resolution order. All rejections use the single error enum (§4).

### `list_cameras`
→ `[{name, backend, unique_id, human_name, status, formats_top: [{w,h,fps,fourcc}],
controls_supported: [ids], notes}]` — `formats_top` = all supported formats sorted by pixel
count descending (cap 8), produced in the descriptor→tool mapping, not per backend, so lists
stay comparable across backends.

### `open_camera(camera, format?, settle_ms?)`
→ `{name, actual_format, settle_ms_used, controls_current}` — pre-warms a session (format +
settle) without capturing.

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
them): resolve → open-on-demand → apply format (if changed) → apply control overrides →
settle pipeline (§7) → exposure lock → post-lock delay → grab fresh frame → encode (outside
any lock) → release/keep session. Any focus/exposure-affecting control change forces a
re-settle (§7).
Result:
- `ImageContent` (JPEG, downscaled to `max_inline_width`, q≈85) — what the model sees;
- text block: `{file_path, actual_width, actual_height, fourcc, settle_ms_used,
  exposure_locked, controls_applied: {...}, controls_rejected: [{id, reason}],
  camera, timestamp, inline_width, source: "nokhwa-avf"}` — **quality metadata** so the agent
  knows the provenance of what it sees (research gap #4). `controls_rejected` reasons come
  from the §4 enum. `file_path` stays absolute so agents can act on it; see §12 privacy.

### `get_camera_settings(camera)`
→ `{name, status, active_format, controls: [{id, label, current, min, max, step,
auto_supported, manual_supported}], unsupported: [{requested_id, reason}],
profile_persisted: {...}}` — `unsupported` reasons use the §4 enum.

### `set_camera_settings(camera, controls: {id: value}, persist?)`
→ `{applied: {id: {old, new}}, rejected: [{id, reason}]}` — same enum; `not_found` means an
unknown **camera** reference, the control-level codes are `not_supported_by_camera`,
`not_exposed_by_backend`, `out_of_range`.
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
- `webcam-mcp capture <camera> [--format 1920x1080] [--out f.png] [--lock-exposure] [--settle 4500]`
- `webcam-mcp controls <camera>` / `webcam-mcp set <camera> focus_auto=1 …`

## 7. Settle / convergence pipeline (the differentiator)

Ported and parameterized from `capture.swift`'s proven timings (+1 s format switch & AF/AE
start, +4.5 s exposure lock, +5.5 s grab).

**Cold path** (after open or format change):
1. **Convergence**: discard frames until `settle_ms` elapsed (default **4500 ms** — covers
   session start, AF/AE convergence, and the proven +4.5 s lock point; the earlier 1500 ms
   default contradicted this section's own evidence). Do **not** rely on nokhwa draining stale
   buffers (§2); a backend-provided timestamp is a freshness bonus where available, never
   load-bearing.
2. **Exposure lock** (default on for stills): set exposure mode locked where supported
   (macOS: `exposureMode = .locked`) so AE cannot drift between converge and grab; report
   `exposure_locked: true/false` + reason if unsupported.
3. **Post-lock delay**: wait `lock_delay_ms` (default **1000 ms**) so AE settles into the lock
   before the shot — the proven recipe leaves ~1 s between lock and grab.
4. **Grab**: retry up to 3× on empty/stale buffer. The timeout is a **cooperative deadline**
   checked between retry attempts inside the blocking task (~5 s remaining budget): a single
   stuck `frame()` call is not cancellable (`spawn_blocking` tasks cannot be aborted), so worst
   case overshoots by one frame read — covered by the §10 unplug test, and reported as
   `grab_timeout` rather than pretended to be hard.

**Warm path** (session open, format unchanged, no focus/exposure-affecting control change):
skip the step-1 discard loop and keep the existing exposure lock; go straight to grab (step 4)
with a short freshness wait. `settle_ms_used` reports what was actually spent (0 + freshness
wait), which is what makes Goal 2's fast switching measurable.

Every capture reports `settle_ms_used`, whether lock applied, and the actual delivered format
(the device is the source of truth — `capture.swift` proved sessions reset `activeFormat`).

## 8. Registration ("easy to register and use")

- **Build**: `cargo build --release` → `target/release/webcam-mcp` (single static-ish binary;
  links system AVFoundation/V4L2/MediaFoundation — no ffmpeg, no interpreter).
- **Qwen Code**: `qwen mcp add webcam /abs/path/to/webcam-mcp` (documented signature
  `qwen mcp add [options] <name> <commandOrUrl> [args...]`; or the `mcpServers` block in
  `~/.qwen/settings.json` — that edit needs explicit user confirmation per global QWEN.md).
- **Any stdio MCP client** (Claude Desktop etc.):
  `{"mcpServers": {"webcam": {"command": "/abs/path/webcam-mcp"}}}`.
- **Expected latency**: cold capture ≈ 6–9 s (open + 4.5 s settle + 1 s post-lock +
  grab/encode); warm same-format ≈ 1–2 s. Clients with short tool timeouts should raise them
  or pre-warm via `open_camera` — warm sessions are the mitigation, stated dependency and all.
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
*Acceptance*: built-in camera and S600 both listed with stable identity (UniqueString or
name+profile, per the day-1 probe); `capture_photo` returns inline image + full-res file +
metadata; captures at the formats `probe.swift` reports on this machine (1080p/4K on S600;
1440p only if the device actually exposes it) report actual format; control probe round-trip on
S600 (whatever it exposes) with honest rejections from the single enum; unplug mid-session →
structured `device_offline`; **TCC denied → structured `tcc_denied` with the server still
alive**; 4K vs 1080p settle CPU/latency measured on the M5 (the settle discard loop decodes
~45 4K frames per cold capture – if material, settle at the delivery format); works from Qwen
Code after `qwen mcp add`.

**P2 — quality and robustness**
Settings profiles (persist + re-apply on open), warm-session LRU + idle auto-close,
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
Linux (V4L2) + Windows (MSMF) validation on real hardware, CI (fmt/clippy/test, `cargo audit`,
cross-compile checks), unit tests on mock backend, optional: raw-MJPEG grab path for 4K latency,
`image_adjust` post-processing tool (labeled), `record_video`, objc2-AVF backend if probing
showed gaps.
*Acceptance*: same binary + same tools work on Linux with a UVC cam; CI green.

## 10. Verification (end-to-end, on this machine)

1. `cargo build --release && target/release/webcam-mcp cameras` (exercises `nokhwa_initialize()`
   + enumeration) → expect FaceTime HD camera + EMEET S600 with identity + capabilities.
2. `target/release/webcam-mcp capture s600 --format 1920x1080 --out /tmp/s600-1080.png` and
   `--format 3840x2160` at **default settle** (this doubles as the settle-default sanity check)
   → metadata shows actual dims/fourcc; **this also finally runs the pending sharpness
   comparison** (point at the textured target — no people — then 1:1 crops via `magick`, per the
   handoff's open thread).
3. MCP Inspector: `npx @modelcontextprotocol/inspector target/release/webcam-mcp` → exercise
   all six tools, including a control set/get round-trip and an unsupported-control rejection.
4. Register in Qwen Code (`qwen mcp add webcam /abs/path/to/webcam-mcp`), then in a fresh
   session call `list_cameras` + `capture_photo` on each camera and confirm inline image +
   metadata.
5. Switch test: `capture_photo` on built-in, then S600, then built-in again — confirm each
   returns the right camera's actual format (built-in ≠ 4K) and warm reuse (no re-open logs).
6. Unplug test: disconnect S600 mid-session → `capture_photo s600` returns structured
   `device_offline`; `list_cameras` shows it offline without binding its name to another index.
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
- No video recording in v1; no post-processing filters presented as camera settings.
- Binary name: `webcam-mcp`.

## 13. Deviations and upstream bugs found during implementation (2026-12-09)

The P1 implementation exposed four nokhwa 0.10.11 / nokhwa-bindings-macos 0.2.4 defects that
changed the design:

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
  could raise. `objc` is a direct dependency on macOS.
- **The frame queue is unbounded.** A warm session accumulates 1080p frames at ~130 MB/s
  while idle, i.e. gigabytes per minute. `nokhwa` and `nokhwa-bindings-macos` are vendored
  with a two-slot queue and a non-blocking send (`vendor/README.md`); an idle-RSS regression
  test guards it. The cold path flushes the queue after the post-lock delay so the shot is
  fresh (nokhwa's `frame()` returns the oldest queued frame).
- **The session preset overrides the requested format.** `AVCaptureSession` applies its
  default preset (1080p) at `commitConfiguration`, silently undoing an `activeFormat` set
  before the session starts — every capture came back 1920x1080 even for a 640x480 request,
  and `open_stream`'s pre-open `refresh_camera_format()` also discarded the request. The
  vendored `open_stream` now applies the format after `start()` (the proven `capture.swift`
  recipe). `active_format()` reads the device, so responses state what actually runs; the
  reported `fps` comes from `activeVideoMinFrameDuration`, not the advertised range maximum.

Wire-shape deviations from §6, kept because they are simpler for clients: `status` serializes
lowercase (`open`/`closed`/`offline`); `capture_photo.controls_applied` is a list of ids;
`set_camera_settings` returns `applied: [{id, old, new}]` and `rejected: [{id, code, message}]`;
`ControlDescriptor.range` is `{min, max, step}`. `capture_photo.persist_controls` persists
applied values through the same path as `set_camera_settings`. TCC denial at startup keeps the
server alive (empty camera list; every resolve returns `tcc_denied`) instead of exiting.