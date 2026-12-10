//! Settle / convergence pipeline (plan §7).
//!
//! Cold path (after open or format change): convergence discard (`settle_ms`,
//! default 4500) → exposure lock → post-lock delay (`lock_delay_ms`, default
//! 1000) → grab with cooperative deadline (~5 s budget, retry up to 3×; a stuck
//! `frame()` is not cancellable — worst case overshoots by one frame read).
//! Warm path (session open, format unchanged, no focus/exposure-affecting
//! control change): skip convergence, keep the exposure lock, grab a fresh
//! frame. Every capture reports `settle_ms_used` actually spent.
//!
//! Synchronous by design: called inside `tokio::task::spawn_blocking`.

use crate::backend::{
    is_settle_affecting, ActiveFormat, CameraSession, ControlValue, Error, FormatRequest, Frame,
    Result,
};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct SettleConfig {
    /// Convergence discard time after open/format change (plan §7: 4500 ms).
    pub settle_ms: u64,
    /// Post-exposure-lock delay (plan §7: 1000 ms).
    pub lock_delay_ms: u64,
    /// Cooperative deadline for the grab phase (plan §7: ~5 s).
    pub grab_budget: Duration,
    /// Grab retry attempts on `grab_timeout` (plan §7: 3).
    pub max_grab_retries: usize,
    /// Reject a final frame whose capture PTS is older than this. USB webcams
    /// deliver frames roughly 100–200 ms after capture, so 500 ms rejects
    /// idle-queued frames without rejecting normal pipeline latency.
    pub max_frame_age: Duration,
    /// Retries after a stale final frame before returning `stale_frame`.
    pub max_stale_retries: usize,
}

impl Default for SettleConfig {
    fn default() -> Self {
        Self {
            settle_ms: 4500,
            lock_delay_ms: 1000,
            grab_budget: Duration::from_secs(5),
            max_grab_retries: 3,
            max_frame_age: Duration::from_millis(500),
            max_stale_retries: 2,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureRequest {
    /// None = keep the current format.
    pub format: Option<FormatRequest>,
    /// Applied before settle (plan §6 canonical order).
    pub controls: Vec<(String, ControlValue)>,
    pub lock_exposure: bool,
    /// Auto modes the caller/profile explicitly pins. The cold path does not
    /// re-enable these; request controls that touch a mode pin it implicitly.
    pub pinned_modes: Vec<String>,
}

/// Continuous modes re-entered before a cold settle (plan §7: converge in
/// auto, then lock for the shot).
pub const CONTINUOUS_MODES: [&str; 3] = ["focus_auto", "exposure_auto", "whitebalance_auto"];

/// The continuous mode a control belongs to, if any. A manual focus/exposure/
/// white-balance control pins its auto mode: re-enabling auto would fight the
/// value the caller just set.
pub fn auto_mode_for_control(id: &str) -> Option<&'static str> {
    if id.starts_with("focus") {
        Some("focus_auto")
    } else if id.starts_with("exposure") {
        Some("exposure_auto")
    } else if id.starts_with("whitebalance") {
        Some("whitebalance_auto")
    } else {
        None
    }
}

/// Auto modes pinned by a set of control ids (request or persisted profile).
pub fn pinned_auto_modes<'a, I>(ids: I) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut pinned: Vec<String> = Vec::new();
    for id in ids {
        if let Some(mode) = auto_mode_for_control(id) {
            if !pinned.iter().any(|p| p == mode) {
                pinned.push(mode.to_string());
            }
        }
    }
    pinned
}

fn effective_pinned_modes(req: &CaptureRequest) -> Vec<String> {
    let mut pinned = req.pinned_modes.clone();
    for (id, _) in &req.controls {
        if let Some(mode) = auto_mode_for_control(id) {
            if !pinned.iter().any(|p| p == mode) {
                pinned.push(mode.to_string());
            }
        }
    }
    pinned
}

/// Canonical control write order (plan §6): value controls (bias, zoom, manual
/// focus, brightness, ...) before mode flags. The exposure lock is applied
/// after settle by the capture pipeline.
pub fn control_order(id: &str) -> u8 {
    match id {
        "focus_auto" | "exposure_auto" | "whitebalance_auto" => 1,
        _ => 0,
    }
}

/// Re-enter continuous AF/AE/WB before convergence. Best effort: a camera that
/// does not expose a mode still settles, and the caller reports the lock state
/// it actually observed.
pub fn restore_continuous_modes(session: &mut dyn CameraSession, pinned: &[String]) {
    for mode in CONTINUOUS_MODES {
        if pinned.iter().any(|p| p == mode) {
            continue;
        }
        if let Err(e) = session.set_control(mode, ControlValue::Bool(true)) {
            tracing::debug!(control = mode, error = %e, "continuous mode not re-entered");
        }
    }
}

#[derive(Debug, Clone)]
pub struct CaptureOutcome {
    pub frame: Frame,
    pub actual_format: ActiveFormat,
    pub settle_ms_used: u64,
    pub exposure_lock_requested: bool,
    pub exposure_locked: bool,
    pub exposure_lock_reason: Option<String>,
    pub controls_applied: Vec<String>,
    pub controls_rejected: Vec<(String, String)>,
    pub warm: bool,
}

/// Convergence discard loop (plan §7 step 1). Returns actual elapsed ms.
fn settle_discard(
    session: &mut dyn CameraSession,
    settle_ms: u64,
    max_retries: usize,
) -> Result<u64> {
    let start = Instant::now();
    let target = Duration::from_millis(settle_ms);
    let mut retries_left = max_retries;
    let mut iterations: u32 = 0;
    // The wall clock is the real bound; the cap only guards against a source
    // that spins without blocking (5 ms pacing × 100k ≈ 8 min, above the
    // schema's 30 s maximum settle).
    while start.elapsed() < target && iterations < 100_000 {
        iterations += 1;
        let iter_start = Instant::now();
        let mut failed = false;
        match session.grab() {
            Ok(_) => {} // discard — drives the pipeline while AF/AE converge
            Err(Error::GrabTimeout) if retries_left > 0 => {
                retries_left -= 1;
                failed = true;
            }
            Err(e) => return Err(e),
        }
        // Pace fast sources (mocks, high-fps cameras) so the loop covers the
        // full wall-clock settle window; real cameras already block per frame.
        let min_interval = if failed {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(5)
        };
        let elapsed = iter_start.elapsed();
        if elapsed < min_interval {
            std::thread::sleep(min_interval - elapsed);
        }
    }
    Ok(start.elapsed().as_millis() as u64)
}

/// Grab with retries under one cooperative deadline for the whole capture
/// (plan §7 step 4: the budget is what remains after settle, not per grab).
fn grab_with_retries(
    session: &mut dyn CameraSession,
    cfg: &SettleConfig,
    deadline: Instant,
) -> Result<Frame> {
    let mut attempts: usize = 0;
    loop {
        if Instant::now() >= deadline {
            return Err(Error::GrabTimeout);
        }
        match session.grab() {
            Ok(frame) => return Ok(frame),
            Err(Error::GrabTimeout) => {
                attempts += 1;
                if attempts >= cfg.max_grab_retries || Instant::now() >= deadline {
                    return Err(Error::GrabTimeout);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Age of a frame from its device PTS, when the backend provides one.
fn frame_age(frame: &Frame) -> Option<Duration> {
    frame
        .timestamp
        .map(|ts| Instant::now().saturating_duration_since(ts))
}

/// Grab a frame and reject a stale one. With the vendored one-slot queue a
/// single flush empties the queue, so the next delivered frame is fresh; the
/// PTS check is the backstop for a stalled producer or a device that ignores
/// the flush.
fn grab_fresh(
    session: &mut dyn CameraSession,
    cfg: &SettleConfig,
    deadline: Instant,
) -> Result<Frame> {
    let mut stale: usize = 0;
    loop {
        let frame = grab_with_retries(session, cfg, deadline)?;
        match frame_age(&frame) {
            Some(age) if age > cfg.max_frame_age => {
                stale += 1;
                if stale > cfg.max_stale_retries || Instant::now() >= deadline {
                    return Err(Error::StaleFrame);
                }
            }
            _ => return Ok(frame),
        }
    }
}

/// Discard queued frames before the shot. The flush itself can block (the
/// backend read has its own timeout), so the absolute grab deadline is checked
/// before and after it: a slow flush must not silently buy a second budget.
fn flush_queued(session: &mut dyn CameraSession, deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(Error::GrabTimeout);
    }
    match session.flush() {
        Ok(()) | Err(Error::GrabTimeout) => {}
        Err(e) => return Err(e),
    }
    if Instant::now() >= deadline {
        return Err(Error::GrabTimeout);
    }
    Ok(())
}

/// True when the device currently reports exposure locked. `exposure_auto` is
/// the tool-facing boolean (`false` = locked); `None` when the camera does not
/// expose it. A failed control read is an error, not "unlocked".
fn exposure_locked_now(session: &mut dyn CameraSession) -> Result<Option<bool>> {
    let controls = session.controls()?;
    let current = controls
        .iter()
        .find(|c| c.id == "exposure_auto")
        .and_then(|c| c.current.as_ref());
    Ok(match current {
        Some(ControlValue::Bool(auto)) => Some(!*auto),
        _ => None,
    })
}

fn try_lock_exposure(session: &mut dyn CameraSession) -> Result<(bool, Option<String>)> {
    match session.set_control("exposure_auto", ControlValue::Bool(false)) {
        Ok(()) => Ok((true, None)),
        Err(e @ (Error::NotSupportedByCamera { .. } | Error::NotExposedByBackend { .. })) => {
            Ok((false, Some(e.to_string())))
        }
        Err(e) => Err(e),
    }
}

/// Run a capture (plan §6 canonical order + §7 settle semantics).
///
/// `session_warm` comes from the registry take-out protocol and already means
/// "open **and settled**": a freshly opened or invalidated session must
/// converge even when the request changes nothing.
pub fn run_capture(
    session: &mut dyn CameraSession,
    session_warm: bool,
    req: &CaptureRequest,
    cfg: &SettleConfig,
) -> Result<CaptureOutcome> {
    // 1. Format first — a format change forces the cold path.
    let format_changed = match &req.format {
        Some(f) if !session.format_satisfied(f)? => {
            session.set_format(f)?;
            true
        }
        _ => false,
    };

    // 2. Controls before settle so the convergence window covers them (plan §6).
    // Only an actually-changed focus/exposure/zoom/WB value invalidates the
    // settled state; resending the current value stays warm.
    let mut controls_applied = Vec::new();
    let mut controls_rejected = Vec::new();
    let mut controls_affect_settle = false;
    let before = session.controls()?;
    // Stable sort: value controls first, then mode flags. Request order is
    // preserved within each group.
    let mut ordered: Vec<&(String, ControlValue)> = req.controls.iter().collect();
    ordered.sort_by_key(|(id, _)| control_order(id));
    for (id, value) in ordered {
        let changed = before
            .iter()
            .find(|c| &c.id == id)
            .and_then(|c| c.current.clone())
            != Some(value.clone());
        if !changed {
            // No-op writes still appear in the response; the device is not
            // touched, so an unchanged focus value cannot invalidate warmth.
            controls_applied.push(id.clone());
            continue;
        }
        match session.set_control(id, value.clone()) {
            Ok(()) => {
                controls_applied.push(id.clone());
                if is_settle_affecting(id) {
                    controls_affect_settle = true;
                }
            }
            Err(e) => controls_rejected.push((id.clone(), e.code().to_string())),
        }
    }

    // 3. Warm determination (plan §7): an open, settled session, unchanged
    // format, and no effective focus/exposure-affecting control change.
    let warm = session_warm && !format_changed && !controls_affect_settle;

    let settle_ms_used: u64;
    let exposure_locked: bool;
    let mut exposure_lock_reason: Option<String> = None;

    let frame = if warm {
        let t0 = Instant::now();
        // Warm path: no convergence. Best-effort lock — if the device is not
        // locked yet, a new lock needs the post-lock delay.
        if req.lock_exposure {
            match exposure_locked_now(session)? {
                Some(true) => exposure_locked = true,
                _ => {
                    let (applied, reason) = try_lock_exposure(session)?;
                    exposure_locked = applied;
                    exposure_lock_reason = reason;
                    if applied {
                        std::thread::sleep(Duration::from_millis(cfg.lock_delay_ms));
                    }
                }
            }
        } else {
            exposure_locked = exposure_locked_now(session)?.unwrap_or(false);
            if exposure_locked {
                exposure_lock_reason = Some("already locked; lock not requested".into());
            }
        }
        let deadline = Instant::now() + cfg.grab_budget;
        // The one-slot queue holds at most one stale frame; flush pops it, and
        // grab_fresh rejects a frame whose PTS is older than the budget.
        flush_queued(session, deadline)?;
        let frame = grab_fresh(session, cfg, deadline)?;
        settle_ms_used = t0.elapsed().as_millis() as u64;
        frame
    } else {
        // Cold path: converge → lock → post-lock delay → fresh grab. The
        // post-lock sleep lets stale frames queue up, so flush once before
        // taking the shot.
        let t0 = Instant::now();
        // Re-enter auto modes first: a session may still carry the previous
        // shot's exposure lock, and settling a locked camera cannot converge.
        restore_continuous_modes(session, &effective_pinned_modes(req));
        settle_discard(session, cfg.settle_ms, cfg.max_grab_retries)?;
        if req.lock_exposure {
            let (applied, reason) = try_lock_exposure(session)?;
            exposure_locked = applied;
            exposure_lock_reason = reason;
            if applied {
                std::thread::sleep(Duration::from_millis(cfg.lock_delay_ms));
            }
        } else {
            exposure_locked = exposure_locked_now(session)?.unwrap_or(false);
            if exposure_locked {
                exposure_lock_reason = Some("already locked; no auto convergence".into());
            }
        }
        let deadline = Instant::now() + cfg.grab_budget;
        flush_queued(session, deadline)?;
        let frame = grab_fresh(session, cfg, deadline)?;
        settle_ms_used = t0.elapsed().as_millis() as u64;
        frame
    };

    let actual_format = session.active_format()?;
    if frame.width != actual_format.width || frame.height != actual_format.height {
        return Err(Error::FrameFormatMismatch {
            frame: format!("{}x{}", frame.width, frame.height),
            active: format!("{}x{}", actual_format.width, actual_format.height),
        });
    }
    Ok(CaptureOutcome {
        frame,
        actual_format,
        settle_ms_used,
        exposure_lock_requested: req.lock_exposure,
        exposure_locked,
        exposure_lock_reason,
        controls_applied,
        controls_rejected,
        warm,
    })
}

/// Convergence-only pass for `open_camera` pre-warm (plan §6): re-enter auto
/// modes, converge, then restore the modes the device had before so a
/// pre-warmed session is as ready as it was (a prior exposure lock stays
/// locked and the next warm capture does not pay the post-lock delay).
/// `pinned` comes from the persisted profile.
pub fn settle_only(
    session: &mut dyn CameraSession,
    settle_ms: u64,
    pinned: &[String],
) -> Result<u64> {
    let before = session.controls()?;
    let saved: Vec<(String, ControlValue)> = CONTINUOUS_MODES
        .iter()
        .filter(|mode| !pinned.iter().any(|p| p == *mode))
        .filter_map(|mode| {
            before
                .iter()
                .find(|c| c.id == *mode)
                .and_then(|c| c.current.clone())
                .map(|value| ((*mode).to_string(), value))
        })
        .collect();

    restore_continuous_modes(session, pinned);
    let used = settle_discard(session, settle_ms, 3)?;

    for (id, value) in saved {
        if let Err(e) = session.set_control(&id, value) {
            tracing::debug!(control = %id, error = %e, "pre-warm mode restore failed");
        }
    }
    Ok(used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockSession;
    use crate::backend::ValueType;

    fn cold_cfg(settle_ms: u64) -> SettleConfig {
        SettleConfig {
            settle_ms,
            lock_delay_ms: 0,
            ..Default::default()
        }
    }

    #[test]
    fn cold_capture_settles_and_locks() {
        let mut s = MockSession::new_small();
        let req = CaptureRequest {
            lock_exposure: true,
            ..Default::default()
        };
        let out = run_capture(&mut s, false, &req, &cold_cfg(100)).unwrap();
        assert!(out.settle_ms_used >= 100);
        assert!(!out.warm);
        assert!(out.exposure_locked);
        assert!(out.exposure_lock_reason.is_none());
        assert_eq!(out.actual_format.width, 64);
        assert_eq!(out.frame.width, 64);
    }

    #[test]
    fn retries_transient_grab_failures() {
        let mut s = MockSession::new_small();
        s.grab_failures_left = 2;
        let req = CaptureRequest::default();
        let out = run_capture(&mut s, false, &req, &cold_cfg(100)).unwrap();
        assert_eq!(
            s.grab_failures_left, 0,
            "both transient failures must be retried before the frame is accepted"
        );
        assert_eq!(out.frame.height, 48);
    }

    #[test]
    fn timeout_is_bounded() {
        let mut s = MockSession::new_small();
        s.grab_failures_left = usize::MAX / 2;
        let cfg = SettleConfig {
            settle_ms: 0,
            lock_delay_ms: 0,
            grab_budget: Duration::from_millis(200),
            max_grab_retries: 3,
            ..Default::default()
        };
        let req = CaptureRequest::default();
        let t0 = Instant::now();
        let err = run_capture(&mut s, false, &req, &cfg).unwrap_err();
        assert_eq!(err.code(), "grab_timeout");
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn warm_path_skips_settle_even_with_defaults() {
        let mut s = MockSession::new_small();
        // Already locked from the cold capture that made this session warm;
        // a warm capture must not re-lock or sleep.
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        let cfg = SettleConfig::default(); // settle_ms = 4500!
        let req = CaptureRequest {
            controls: vec![("brightness".into(), ControlValue::Int(60))],
            lock_exposure: true,
            ..Default::default()
        };
        let t0 = Instant::now();
        let out = run_capture(&mut s, true, &req, &cfg).unwrap();
        assert!(out.warm);
        assert!(out.settle_ms_used < 500);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "warm capture slept through the cold settle"
        );
    }

    #[test]
    fn format_change_forces_cold() {
        let mut s = MockSession::new_small();
        let req = CaptureRequest {
            format: Some(FormatRequest {
                width: Some(1280),
                height: Some(720),
                fps: None,
                fourcc: None,
            }),
            ..Default::default()
        };
        let out = run_capture(&mut s, true, &req, &cold_cfg(100)).unwrap();
        assert!(!out.warm);
        assert_eq!(out.actual_format.width, 1280);
        assert_eq!(out.actual_format.height, 720);
    }

    #[test]
    fn matching_partial_format_stays_warm() {
        let mut s = MockSession::new_small(); // 64x48
        let req = CaptureRequest {
            format: Some(FormatRequest {
                width: Some(64),
                height: Some(48),
                fps: None,
                fourcc: None,
            }),
            ..Default::default()
        };
        let out = run_capture(&mut s, true, &req, &cold_cfg(100)).unwrap();
        assert!(out.warm);
    }

    #[test]
    fn focus_control_forces_cold() {
        let mut s = MockSession::new_small();
        let req = CaptureRequest {
            controls: vec![("focus_auto".into(), ControlValue::Bool(false))],
            ..Default::default()
        };
        let out = run_capture(&mut s, true, &req, &cold_cfg(100)).unwrap();
        assert!(!out.warm);
    }

    #[test]
    fn exposure_lock_unsupported_is_not_fatal() {
        let mut s = MockSession::new_small();
        s.controls.retain(|c| c.id != "exposure_auto");
        let req = CaptureRequest {
            lock_exposure: true,
            ..Default::default()
        };
        let out = run_capture(&mut s, false, &req, &cold_cfg(100)).unwrap();
        assert!(!out.exposure_locked);
        assert!(out.exposure_lock_reason.is_some());
    }

    #[test]
    fn rejected_control_does_not_abort() {
        let mut s = MockSession::new_small();
        let req = CaptureRequest {
            controls: vec![("brightness".into(), ControlValue::Int(999))],
            ..Default::default()
        };
        let out = run_capture(&mut s, false, &req, &cold_cfg(100)).unwrap();
        assert!(out.controls_applied.is_empty());
        assert_eq!(
            out.controls_rejected,
            vec![("brightness".to_string(), "out_of_range".to_string())]
        );
        // Value unchanged (mock rejected it).
        let brightness = s.controls.iter().find(|c| c.id == "brightness").unwrap();
        assert_eq!(brightness.current, Some(ControlValue::Int(50)));
        assert_eq!(brightness.value_type, ValueType::Int);
    }

    #[test]
    fn stale_frame_is_rejected() {
        let mut s = MockSession::new_small();
        s.stale_by = Some(Duration::from_secs(5));
        let req = CaptureRequest::default();
        let err = run_capture(&mut s, true, &req, &cold_cfg(0)).unwrap_err();
        assert_eq!(err.code(), "stale_frame");
    }

    #[test]
    fn frame_format_mismatch_is_rejected() {
        let mut s = MockSession::new_small(); // active 64x48
        s.frame_size = Some((32, 24));
        let req = CaptureRequest::default();
        let err = run_capture(&mut s, true, &req, &cold_cfg(0)).unwrap_err();
        assert_eq!(err.code(), "frame_format_mismatch");
        assert!(err.to_string().contains("32x24"));
        assert!(err.to_string().contains("64x48"));
    }

    #[test]
    fn unchanged_control_is_not_written() {
        let mut s = MockSession::new_small(); // brightness = 50
        s.control_writes.clear();
        let req = CaptureRequest {
            controls: vec![("brightness".into(), ControlValue::Int(50))],
            ..Default::default()
        };
        let out = run_capture(&mut s, true, &req, &cold_cfg(0)).unwrap();
        assert!(out.warm);
        assert_eq!(out.controls_applied, vec!["brightness".to_string()]);
        assert!(
            !s.control_writes.iter().any(|(id, _)| id == "brightness"),
            "an unchanged value must not be written"
        );
    }

    #[test]
    fn value_controls_are_written_before_mode_controls() {
        let mut s = MockSession::new_small();
        s.control_writes.clear();
        let req = CaptureRequest {
            // Deliberately mode-first; the pipeline must reorder.
            controls: vec![
                ("focus_auto".into(), ControlValue::Bool(false)),
                ("brightness".into(), ControlValue::Int(60)),
            ],
            ..Default::default()
        };
        run_capture(&mut s, false, &req, &cold_cfg(0)).unwrap();
        let brightness = s
            .control_writes
            .iter()
            .position(|(id, _)| id == "brightness")
            .expect("brightness written");
        let focus = s
            .control_writes
            .iter()
            .position(|(id, v)| id == "focus_auto" && v == &ControlValue::Bool(false))
            .expect("focus written");
        assert!(
            brightness < focus,
            "value controls must precede mode flags: {:?}",
            s.control_writes
        );
    }

    #[test]
    fn control_read_failure_surfaces() {
        let mut s = MockSession::new_small();
        s.fail_controls = true;
        let req = CaptureRequest::default();
        let err = run_capture(&mut s, true, &req, &cold_cfg(0)).unwrap_err();
        assert_eq!(err.code(), "backend_error");
        assert!(err.to_string().contains("controls read failed"));
    }

    #[test]
    fn slow_flush_does_not_extend_the_budget() {
        let mut s = MockSession::new_small();
        s.flush_delay = Some(Duration::from_millis(300));
        let cfg = SettleConfig {
            settle_ms: 0,
            lock_delay_ms: 0,
            grab_budget: Duration::from_millis(100),
            ..Default::default()
        };
        let req = CaptureRequest::default();
        let t0 = Instant::now();
        let err = run_capture(&mut s, true, &req, &cfg).unwrap_err();
        assert_eq!(err.code(), "grab_timeout");
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(
            s.grab_count, 1,
            "the flush consumed the budget; no grab may start after it"
        );
    }

    #[test]
    fn settle_only_reports_elapsed() {
        let mut s = MockSession::new_small();
        let used = settle_only(&mut s, 100, &[]).unwrap();
        assert!(used >= 100);
    }

    #[test]
    fn cold_capture_reenables_continuous_modes_before_locking() {
        let mut s = MockSession::new_small();
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        s.set_control("focus_auto", ControlValue::Bool(false))
            .unwrap();
        s.control_writes.clear();
        let req = CaptureRequest {
            lock_exposure: true,
            ..Default::default()
        };
        let out = run_capture(&mut s, false, &req, &cold_cfg(0)).unwrap();
        assert!(out.exposure_locked);

        let auto_on = s
            .control_writes
            .iter()
            .position(|(id, v)| id == "exposure_auto" && v == &ControlValue::Bool(true))
            .expect("cold path must re-enter auto exposure");
        let lock_off = s
            .control_writes
            .iter()
            .rposition(|(id, v)| id == "exposure_auto" && v == &ControlValue::Bool(false))
            .expect("capture must lock exposure");
        assert!(auto_on < lock_off, "auto re-entry must precede the lock");
        assert!(s
            .control_writes
            .iter()
            .any(|(id, v)| id == "focus_auto" && v == &ControlValue::Bool(true)));
    }

    #[test]
    fn pinned_modes_are_not_reenabled() {
        let mut s = MockSession::new_small();
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        s.set_control("focus_auto", ControlValue::Bool(false))
            .unwrap();
        s.control_writes.clear();
        let req = CaptureRequest {
            // A manual exposure control pins AE; a profile pin holds AF.
            controls: vec![("exposure_time".into(), ControlValue::Int(10))],
            pinned_modes: vec!["focus_auto".into()],
            ..Default::default()
        };
        run_capture(&mut s, false, &req, &cold_cfg(0)).unwrap();
        assert!(
            !s.control_writes
                .iter()
                .any(|(id, v)| id == "exposure_auto" && v == &ControlValue::Bool(true)),
            "manual exposure request must not re-enable AE"
        );
        assert!(
            !s.control_writes
                .iter()
                .any(|(id, v)| id == "focus_auto" && v == &ControlValue::Bool(true)),
            "pinned focus must not be re-enabled"
        );
    }

    #[test]
    fn cold_capture_without_lock_reports_already_locked() {
        let mut s = MockSession::new_small();
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        let req = CaptureRequest {
            pinned_modes: vec!["exposure_auto".into()],
            lock_exposure: false,
            ..Default::default()
        };
        let out = run_capture(&mut s, false, &req, &cold_cfg(0)).unwrap();
        assert!(out.exposure_locked);
        assert_eq!(
            out.exposure_lock_reason.as_deref(),
            Some("already locked; no auto convergence")
        );
    }

    #[test]
    fn settle_only_reenables_continuous_modes_then_restores() {
        let mut s = MockSession::new_small();
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        s.set_control("focus_auto", ControlValue::Bool(false))
            .unwrap();
        s.control_writes.clear();
        settle_only(&mut s, 0, &[]).unwrap();
        assert!(s
            .control_writes
            .iter()
            .any(|(id, v)| id == "exposure_auto" && v == &ControlValue::Bool(true)));
        // Pre-warm must not leave the camera unlocked: the next warm capture
        // would re-lock and pay the post-lock delay.
        let current = |id: &str| {
            s.controls
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.current.clone())
        };
        assert_eq!(current("exposure_auto"), Some(ControlValue::Bool(false)));
        assert_eq!(current("focus_auto"), Some(ControlValue::Bool(false)));
    }

    #[test]
    fn restore_continuous_modes_respects_pins() {
        let mut s = MockSession::new_small();
        s.set_control("exposure_auto", ControlValue::Bool(false))
            .unwrap();
        s.set_control("focus_auto", ControlValue::Bool(false))
            .unwrap();
        s.control_writes.clear();
        restore_continuous_modes(&mut s, &["exposure_auto".to_string()]);
        assert!(
            !s.control_writes.iter().any(|(id, _)| id == "exposure_auto"),
            "pinned exposure must stay locked"
        );
        assert!(s
            .control_writes
            .iter()
            .any(|(id, v)| id == "focus_auto" && v == &ControlValue::Bool(true)));
    }
}
