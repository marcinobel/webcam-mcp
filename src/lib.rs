//! `webcam-mcp` — MCP server for USB and built-in webcams.
//!
//! Contract-first layout (plan §3): `backend` defines the traits and the single
//! error vocabulary every layer speaks; `pipeline`, `imageio`, `registry`,
//! `profiles`, `server`, and `tools` build on it.

pub mod audit;
pub mod backend;
pub mod config_lock;
pub mod imageio;
pub mod pipeline;
pub mod profiles;
pub mod registry;
pub mod server;
pub mod tools;
