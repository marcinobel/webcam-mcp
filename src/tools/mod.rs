//! MCP tool definitions (plan §6) — implemented by the server workstream.
//!
//! Six tools, camera parameter named `camera` in every one:
//! `list_cameras`, `open_camera`, `capture_photo`, `get_camera_settings`,
//! `set_camera_settings`, `close_camera`.
//! Parameter bounds enforced at the schema boundary (`settle_ms` [0, 30000],
//! `max_inline_width` [64, 3840], controls map ≤ 32 entries) → `invalid_param`.
//!
//! `schema` holds the pinned input/output types (single source of truth);
//! handler modules deserialize with them and emit `structuredContent`.

pub mod schema;
