//! Image encode/downscale (plan §3, §6) — implemented by the pipeline workstream.
//!
//! - Full-res file: PNG (lossless, CNC inspection default) into `<config>/captures`.
//! - Inline: JPEG q≈85, downscaled to `max_inline_width` (default 1280,
//!   bounds [64, 3840]) with the **triangle** resize filter (plan §12).
//! - Encoding happens outside any registry lock (plan §6).
