//! Persisted per-camera settings profiles (plan §3 `profiles.rs`, §5/§6).
//!
//! `profiles.json` in the config dir: registry name → backend id, unique id
//! (when available), pinned format, persisted control values (applied values
//! only — never rejected ones). Re-applied on open; survives reboot/replug
//! (P2 acceptance: name→unique-id rebind where available, else name+profile).