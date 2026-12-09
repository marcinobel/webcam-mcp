//! rmcp server wiring (plan §3, §6) — implemented by the server workstream.
//!
//! - `#[tool_router]`/`#[tool_handler]` + `ServerHandler`; all rmcp types stay
//!   isolated in this module and `tools/` (plan §11).
//! - Every tool declares `outputSchema` and returns `structuredContent` with a
//!   mirrored JSON text block; `capture_photo` adds an inline `ImageContent`.
//! - Map `backend::Error` → MCP errors via `Error::code()` — single vocabulary.
//! - stdout is the MCP stdio channel: `tracing` goes to stderr only.
//! - Startup calls `nokhwa_initialize()` (plan §3/§10).
