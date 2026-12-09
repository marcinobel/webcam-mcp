//! Camera registry + warm-session cache (plan §5) — implemented by the server workstream.
//!
//! - Resolution order: registry name → unique string → unambiguous human-name
//!   substring → index (flagged unstable).
//! - `tokio::sync::Mutex<HashMap<Name, SessionEntry>>`; lock held ONLY for map
//!   mutations, never across settle/grab/await.
//! - Take-out protocol: a capture removes its `SessionEntry` for its duration
//!   (⇒ one in-flight capture per camera) and re-inserts/removes on completion
//!   or error. Global in-flight cap 4 → `device_busy`.
//! - Profiles in `<config>/webcam-mcp/profiles.json`; never rebind a missing
//!   camera's name to a new index silently.