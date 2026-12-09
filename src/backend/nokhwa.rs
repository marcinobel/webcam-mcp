//! nokhwa backend (plan §4/§5) — implemented by the backend workstream.
//!
//! Requirements recap (see plan §2/§4/§5):
//! - `nokhwa_initialize()` before any enumeration; `nokhwa_check()` behind a flag.
//! - `Camera` is `!Send`/`!Sync` without `camera-sync-impl` — pin `Send` with a
//!   compile-time assertion here (`assert_send::<NokhwaSession>()`).
//! - Identity: probe whether `CameraIndex::UniqueString` is populated on macOS;
//!   report it honestly in `CameraDescriptor::unique_string` (plan §5 day-1 probe).
//! - Map `KnownCameraControl` ⇄ tool-facing snake_case ids; never emulate
//!   unsupported controls (plan §6).
//! - FourCC strings as the backend reports them (e.g. "YUY2", "MJPG", "I420").
