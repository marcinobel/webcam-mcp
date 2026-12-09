//! Settle / convergence pipeline (plan §7) — implemented by the pipeline workstream.
//!
//! Cold path: convergence discard (`settle_ms`, default 4500) → exposure lock →
//! post-lock delay (`lock_delay_ms`, default 1000) → grab with cooperative
//! deadline (~5 s budget, retry up to 3×; a stuck `frame()` is not cancellable).
//! Warm path: session open + format unchanged + no focus/exposure-affecting
//! control change → skip discard loop, keep exposure lock, grab fresh frame.
//! Every capture reports `settle_ms_used` actually spent.
