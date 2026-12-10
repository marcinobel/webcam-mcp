//! Camera registry + warm-session cache (plan §5) — concurrency core.
//!
//! - Resolution order: registry name → unique string → unambiguous human-name
//!   substring → index (flagged unstable).
//! - `std::sync::Mutex<State>`; the lock is held ONLY for map mutations,
//!   never across settle/grab/await. A capture TAKES its session out of the
//!   map for the duration (⇒ at most one in-flight capture per camera) and
//!   re-inserts or drops it on completion. A shared `Reservation` keeps the
//!   camera reserved until the blocking task really finishes, even if the
//!   async future is dropped.
//! - Global in-flight cap (default 4) → `device_busy`.
//! - Profiles in `<config>/webcam-mcp/profiles.json`; a missing camera is
//!   reported offline and its name is never silently rebound to another index.

use crate::backend::{
    ActiveFormat, CameraBackend, CameraDescriptor, CameraSession, ControlDescriptor, ControlValue,
    Error, FormatRequest, Result,
};
use crate::pipeline::{control_order, pinned_auto_modes, restore_continuous_modes};
use crate::profiles::{Profile, Profiles};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex as AsyncMutex};

#[derive(Debug, Clone)]
pub struct RegistryConfig {
    /// `<config>/webcam-mcp` — profiles.json lives here.
    pub config_dir: PathBuf,
    /// Warm-session LRU cap (plan §5: 4).
    pub warm_cap: usize,
    /// Global in-flight capture cap (plan §5: 4).
    pub max_in_flight: usize,
    /// Minimum interval between automatic recovery refreshes (plan §2.2: 1 s).
    pub refresh_throttle: Duration,
}

impl RegistryConfig {
    pub fn with_config_dir(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            warm_cap: 4,
            max_in_flight: 4,
            refresh_throttle: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CameraStatus {
    Open,
    Closed,
    Offline,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct CameraSummary {
    pub name: String,
    pub human_name: String,
    pub backend: String,
    pub unique_string: Option<String>,
    pub index: u32,
    pub status: CameraStatus,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct ControlChange {
    pub id: String,
    pub old: Option<ControlValue>,
    pub new: ControlValue,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct ControlRejection {
    pub id: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct SettingsOutcome {
    pub applied: Vec<ControlChange>,
    pub rejected: Vec<ControlRejection>,
}

#[derive(Debug, Clone)]
struct CameraEntry {
    name: String,
    descriptor: CameraDescriptor,
    present: bool,
}

struct SessionEntry {
    session: Box<dyn CameraSession + Send>,
    opened_at: Instant,
    /// The session has converged (cold settle or pre-warm) and no
    /// settle-affecting change happened since. "Warm" captures require this.
    settled: bool,
}

type CaptureTaskResult<T> = (
    Result<(T, bool)>,
    Option<Box<dyn CameraSession + Send>>,
    Vec<ControlRejection>,
    // Settled bit to store when the task failed but kept the session.
    bool,
);

/// Shared reservation for one camera name. The blocking task and the async
/// caller each hold a clone; whichever drops last releases `busy` and the
/// global in-flight slot. This covers a dropped future (the task keeps the
/// reservation until it really finishes) and a panicking task.
struct ReservationInner {
    state: Arc<StdMutex<State>>,
    name: String,
}

impl Drop for ReservationInner {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.busy.remove(&self.name);
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}

#[derive(Clone)]
struct Reservation(
    /// Held for its `Drop` impl; the pointer itself is never read.
    #[allow(dead_code)]
    Arc<ReservationInner>,
);

impl Reservation {
    fn new(state: Arc<StdMutex<State>>, name: String) -> Self {
        Self(Arc::new(ReservationInner { state, name }))
    }
}

/// Close only when the device handle itself is unusable. A timeout, stale
/// frame, rejected control, or backend hiccup leaves a usable warm session.
fn keep_session_on_error(e: &Error) -> bool {
    !matches!(
        e,
        Error::DeviceOffline(_) | Error::TccDenied | Error::DeviceBusy(_)
    )
}

/// Validation errors are raised before the stream is touched, so a warm
/// session is still warm afterwards. Grab and backend failures are not.
fn error_preserves_settled(e: &Error) -> bool {
    matches!(
        e,
        Error::NotSupportedByCamera { .. } | Error::InvalidParam(_) | Error::OutOfRange { .. }
    )
}

#[derive(Default)]
struct State {
    cameras: Vec<CameraEntry>,
    sessions: HashMap<String, SessionEntry>,
    busy: HashSet<String>,
    in_flight: usize,
    /// Persisted controls rejected when a session was opened, keyed by camera.
    open_errors: HashMap<String, Vec<ControlRejection>>,
    /// Enumeration was refused by macOS TCC. Keep the server alive and let
    /// each tool answer with `tcc_denied` instead of exiting at startup.
    tcc_denied: bool,
}

#[derive(Clone, Debug)]
enum ReadyState {
    Pending,
    Ready,
    Failed(Error),
}

pub struct Registry {
    backend: Arc<dyn CameraBackend>,
    cfg: RegistryConfig,
    /// Synchronous because the reservation Drop must release it; it is only
    /// ever held for map mutations, never across an await or blocking I/O.
    state: Arc<StdMutex<State>>,
    profiles: AsyncMutex<Profiles>,
    /// Serializes `profiles.json` writes (which run in `spawn_blocking`).
    persist_lock: AsyncMutex<()>,
    /// Serializes full refreshes and publishes readiness to tools.
    refresh_lock: AsyncMutex<()>,
    ready_tx: watch::Sender<ReadyState>,
    ready_rx: watch::Receiver<ReadyState>,
    /// Last full-refresh attempt, for the automatic recovery throttle.
    last_refresh: StdMutex<Instant>,
}

impl Registry {
    pub fn new(backend: Arc<dyn CameraBackend>, cfg: RegistryConfig) -> Self {
        let profiles = Profiles::load(&cfg.config_dir);
        let (ready_tx, ready_rx) = watch::channel(ReadyState::Pending);
        Self {
            backend,
            cfg,
            state: Arc::new(StdMutex::new(State::default())),
            profiles: AsyncMutex::new(profiles),
            persist_lock: AsyncMutex::new(()),
            refresh_lock: AsyncMutex::new(()),
            ready_tx,
            ready_rx,
            last_refresh: StdMutex::new(Instant::now()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Wait until startup enumeration finishes. A timeout returns
    /// `tcc_pending` while the background refresh keeps running; a non-TCC
    /// failure returns its error. TCC denial is Ready — tools then answer
    /// `tcc_denied` from the registry state.
    pub async fn ensure_ready(&self, timeout: Duration) -> Result<()> {
        let mut rx = self.ready_rx.clone();
        loop {
            match rx.borrow().clone() {
                ReadyState::Ready => return Ok(()),
                ReadyState::Failed(e) => return Err(e),
                ReadyState::Pending => {}
            }
            match tokio::time::timeout(timeout, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err(Error::Backend("registry refresh task stopped".into())),
                Err(_) => return Err(Error::TccPending),
            }
        }
    }

    /// Enumerate the backend and reconcile with persisted profiles.
    /// Call once at startup (and on explicit refresh).
    pub async fn refresh(&self) -> Result<()> {
        *self
            .last_refresh
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        let _guard = self.refresh_lock.lock().await;
        let result = self.refresh_inner().await;
        let state = match &result {
            Ok(()) => ReadyState::Ready,
            Err(e) => ReadyState::Failed(e.clone()),
        };
        self.ready_tx.send_replace(state);
        result
    }

    /// Recovery refresh for a replug or permission grant, at most once per
    /// `refresh_throttle`. Returns true when a refresh actually ran and
    /// succeeded.
    pub async fn refresh_throttled(&self) -> bool {
        {
            let mut last = self
                .last_refresh
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if last.elapsed() < self.cfg.refresh_throttle {
                return false;
            }
            *last = Instant::now();
        }
        match self.refresh().await {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!(error = %e, "recovery refresh failed");
                false
            }
        }
    }

    async fn refresh_inner(&self) -> Result<()> {
        let backend = self.backend.clone();
        let enumerated = tokio::task::spawn_blocking(move || backend.list())
            .await
            .map_err(|e| Error::Backend(format!("enumerate task: {e}")))?;
        let descriptors = match enumerated {
            Ok(d) => d,
            Err(e @ Error::TccDenied) => {
                // Keep serving: tools answer `tcc_denied` until permission is
                // granted and the process restarts (plan §8/§11).
                let mut state = self.state();
                state.cameras.clear();
                state.sessions.clear();
                state.tcc_denied = true;
                tracing::warn!(error = %e, "camera enumeration denied by TCC; serving tcc_denied errors");
                return Ok(());
            }
            Err(e) => return Err(e),
        };

        let (snapshot, profiles_changed, gone) = {
            let mut profiles = self.profiles.lock().await;
            let mut state = self.state();
            state.tcc_denied = false;
            let mut profiles_changed = false;

            // Match each descriptor to a persisted profile: unique string first,
            // then human name + last index as the weak fallback (plan §5).
            let mut matched: Vec<bool> = vec![false; profiles.cameras.len()];
            let mut seen: Vec<(CameraDescriptor, Option<usize>)> = Vec::new();
            for d in descriptors {
                let by_unique = profiles
                    .cameras
                    .iter()
                    .enumerate()
                    .find(|(i, p)| {
                        !matched[*i]
                            && p.unique_string.is_some()
                            && p.unique_string == d.unique_string
                    })
                    .map(|(i, _)| i);
                let by_weak = profiles
                    .cameras
                    .iter()
                    .enumerate()
                    .find(|(i, p)| {
                        !matched[*i]
                            && p.unique_string.is_none()
                            && d.unique_string.is_none()
                            && p.human_name == d.human_name
                            && p.last_index == Some(d.index)
                    })
                    .map(|(i, _)| i);
                let idx = by_unique.or(by_weak);
                if let Some(i) = idx {
                    matched[i] = true;
                }
                seen.push((d, idx));
            }

            let mut cameras = Vec::new();
            for (d, idx) in seen {
                let name = match idx {
                    Some(i) => {
                        let p = &mut profiles.cameras[i];
                        if p.last_index != Some(d.index) || p.human_name != d.human_name {
                            p.last_index = Some(d.index);
                            p.human_name = d.human_name.clone();
                            profiles_changed = true;
                        }
                        p.name.clone()
                    }
                    None => {
                        let name = unique_slug(&d.human_name, &profiles);
                        profiles.cameras.push(Profile {
                            name: name.clone(),
                            backend: d.backend.clone(),
                            unique_string: d.unique_string.clone(),
                            last_index: Some(d.index),
                            human_name: d.human_name.clone(),
                            label: None,
                            format: None,
                            controls: Default::default(),
                        });
                        profiles_changed = true;
                        name
                    }
                };
                cameras.push(CameraEntry {
                    name,
                    descriptor: d,
                    present: true,
                });
            }

            // Persisted cameras that did not appear → offline, name reserved.
            for (i, p) in profiles.cameras.iter().enumerate() {
                if matched.get(i).copied().unwrap_or(false) {
                    continue;
                }
                if cameras.iter().any(|c| c.name == p.name) {
                    continue;
                }
                cameras.push(CameraEntry {
                    name: p.name.clone(),
                    descriptor: CameraDescriptor {
                        backend: p.backend.clone(),
                        index: p.last_index.unwrap_or(0),
                        unique_string: p.unique_string.clone(),
                        human_name: p.human_name.clone(),
                    },
                    present: false,
                });
            }

            // Sessions for cameras that vanished are closed after the state lock is
            // released: dropping a Camera stops its stream (blocking I/O).
            let mut gone: Vec<(Box<dyn CameraSession + Send>, Vec<String>)> = Vec::new();
            let mut kept = HashMap::new();
            for (name, entry) in state.sessions.drain() {
                if cameras.iter().any(|c| c.present && c.name == name) {
                    kept.insert(name, entry);
                } else {
                    let pinned = profiles
                        .get(&name)
                        .map(|p| pinned_auto_modes(p.controls.keys().map(String::as_str)))
                        .unwrap_or_default();
                    gone.push((entry.session, pinned));
                }
            }
            state.sessions = kept;
            state.cameras = cameras;

            let snapshot = profiles.clone();
            (snapshot, profiles_changed, gone)
        };

        if !gone.is_empty() {
            tokio::task::spawn_blocking(move || {
                for (mut session, pinned) in gone {
                    restore_continuous_modes(session.as_mut(), &pinned);
                    let _ = session.close();
                }
            });
        }
        if profiles_changed {
            self.save_profiles(snapshot).await;
        }
        Ok(())
    }

    /// All known cameras, sorted by registry name.
    pub async fn list(&self) -> Vec<CameraSummary> {
        let state = self.state();
        let mut out: Vec<CameraSummary> = state
            .cameras
            .iter()
            .map(|c| Self::summary(&state, c))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Enumeration was refused by macOS TCC; tools should answer `tcc_denied`
    /// rather than an empty camera list.
    pub async fn tcc_denied(&self) -> bool {
        self.state().tcc_denied
    }

    /// Resolution order (plan §5): registry name → unique string →
    /// unambiguous human-name substring → index (unstable) → exact semantic
    /// label (after the machine/name paths fail).
    ///
    /// An offline camera, a global TCC denial, or an unknown name triggers at
    /// most one throttled recovery refresh before the result is final (plan
    /// §2.2: replug/permission grant recovers without a restart).
    pub async fn resolve(&self, reference: &str) -> Result<CameraSummary> {
        let result = match self.resolve_once(reference) {
            Ok(s) => {
                if s.status != CameraStatus::Offline {
                    return Ok(s);
                }
                if self.refresh_throttled().await {
                    self.resolve_once(reference)
                } else {
                    Ok(s)
                }
            }
            Err(e) if matches!(e, Error::TccDenied | Error::NotFound(_)) => {
                if self.refresh_throttled().await {
                    self.resolve_once(reference)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        };
        if matches!(result, Err(Error::NotFound(_))) {
            if let Some(summary) = self.resolve_label(reference).await? {
                return Ok(summary);
            }
        }
        result
    }

    /// Resolve an exact, case-insensitive semantic label. Labels are tried
    /// after machine/name/index resolution and must be unambiguous.
    async fn resolve_label(&self, reference: &str) -> Result<Option<CameraSummary>> {
        let reference = reference.trim();
        let profiles = self.profiles.lock().await;
        let hits: Vec<String> = profiles
            .cameras
            .iter()
            .filter(|p| {
                p.label
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(reference))
            })
            .map(|p| p.name.clone())
            .collect();
        drop(profiles);
        match hits.len() {
            0 => Ok(None),
            1 => {
                let state = self.state();
                let entry = state
                    .cameras
                    .iter()
                    .find(|c| c.name == hits[0])
                    .ok_or_else(|| Error::NotFound(reference.to_string()))?;
                Ok(Some(Self::summary(&state, entry)))
            }
            _ => Err(Error::InvalidParam(format!(
                "camera label '{reference}' is ambiguous; candidates: {}",
                hits.join(", ")
            ))),
        }
    }

    fn resolve_once(&self, reference: &str) -> Result<CameraSummary> {
        let state = self.state();
        let entry = self.resolve_locked(&state, reference)?;
        Ok(Self::summary(&state, entry))
    }

    /// Capabilities for one camera (blocking backend call, off the reactor).
    pub async fn capabilities(&self, reference: &str) -> Result<crate::backend::Capabilities> {
        let entry = {
            let state = self.state();
            self.resolve_locked(&state, reference)?.clone()
        };
        if !entry.present {
            return Err(Error::DeviceOffline(entry.name));
        }
        let backend = self.backend.clone();
        let d = entry.descriptor;
        tokio::task::spawn_blocking(move || backend.capabilities(&d))
            .await
            .map_err(|e| Error::Backend(format!("capabilities task: {e}")))?
    }

    /// Run `f` against the camera's session, opening on demand. Returns the
    /// closure value plus whether the session was warm (already open).
    ///
    /// Take-out protocol: resolve → reserve (busy + global cap) → open-or-take
    /// in `spawn_blocking` → restore/evict. The registry lock is never held
    /// across the blocking work.
    ///
    /// The `warm` passed to `f` means "already open **and settled**": a session
    /// opened by a settings read has not converged and must not take the warm
    /// capture path.
    pub async fn capture<T, F>(&self, reference: &str, f: F) -> Result<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn CameraSession, bool) -> Result<T> + Send + 'static,
    {
        // A non-settling read preserves the settled bit it found: a warm
        // session stays warm, a fresh/unsettled one stays cold.
        self.capture_inner_settled(reference, None, move |s, warm| {
            f(s, warm).map(|value| (value, warm))
        })
        .await
    }

    /// Like [`capture`](Self::capture), but a successful call leaves the
    /// session settled (the caller ran the settle pipeline or pre-warm).
    pub async fn capture_settling<T, F>(&self, reference: &str, f: F) -> Result<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn CameraSession, bool) -> Result<T> + Send + 'static,
    {
        self.capture_inner_settled(reference, None, move |s, warm| {
            f(s, warm).map(|value| (value, true))
        })
        .await
    }

    /// Settling capture that opens a cold session with `format` already applied
    /// (avoids open-at-default followed by a format rebuild).
    pub async fn capture_settling_with_format<T, F>(
        &self,
        reference: &str,
        format: Option<FormatRequest>,
        f: F,
    ) -> Result<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn CameraSession, bool) -> Result<T> + Send + 'static,
    {
        self.capture_inner_settled(reference, format, move |s, warm| {
            f(s, warm).map(|value| (value, true))
        })
        .await
    }

    /// Like [`capture_settling_with_format`](Self::capture_settling_with_format)
    /// but the closure returns the settled bit to store. Used by operations
    /// that close/reopen the session themselves (video recording).
    pub async fn capture_settling_with_format_state<T, F>(
        &self,
        reference: &str,
        format: Option<FormatRequest>,
        f: F,
    ) -> Result<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn CameraSession, bool) -> Result<(T, bool)> + Send + 'static,
    {
        self.capture_inner_settled(reference, format, f).await
    }

    /// Core take-out protocol. The closure returns the value plus the settled
    /// bit to store when the session is reinserted, so a mutation that
    /// invalidates warmth is committed atomically with the reinsert.
    async fn capture_inner_settled<T, F>(
        &self,
        reference: &str,
        open_format: Option<FormatRequest>,
        f: F,
    ) -> Result<(T, bool)>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn CameraSession, bool) -> Result<(T, bool)> + Send + 'static,
    {
        let (entry, session, warm, reservation) = {
            let mut state = self.state();
            let entry = self.resolve_locked(&state, reference)?.clone();
            if !entry.present {
                return Err(Error::DeviceOffline(entry.name));
            }
            if state.busy.contains(&entry.name) {
                return Err(Error::DeviceBusy(format!(
                    "'{}' already has a capture in flight",
                    entry.name
                )));
            }
            if state.in_flight >= self.cfg.max_in_flight {
                return Err(Error::DeviceBusy(format!(
                    "global in-flight cap ({}) reached",
                    self.cfg.max_in_flight
                )));
            }
            state.busy.insert(entry.name.clone());
            state.in_flight += 1;
            let reservation = Reservation::new(self.state.clone(), entry.name.clone());
            let (session, settled_before) = match state.sessions.remove(&entry.name) {
                Some(e) => (Some(e.session), e.settled),
                None => (None, false),
            };
            let warm = session.is_some() && settled_before;
            (entry, session, warm, reservation)
        };

        let backend = self.backend.clone();
        let profile = {
            let profiles = self.profiles.lock().await;
            profiles.get(&entry.name).cloned()
        };
        let pinned_modes = profile
            .as_ref()
            .map(|p| pinned_auto_modes(p.controls.keys().map(String::as_str)))
            .unwrap_or_default();
        let descriptor = entry.descriptor.clone();

        let pinned_for_close = pinned_modes.clone();
        let warm_cap = self.cfg.warm_cap;
        let task_reservation = reservation.clone();
        let joined = tokio::task::spawn_blocking(move || {
            // Keep the reservation alive for the whole blocking task. If the
            // async caller is dropped, this clone releases only when the task
            // really finishes.
            let _task_reservation = task_reservation;
            let mut open_errors = Vec::new();
            let mut session = match session {
                Some(s) => s,
                None => match open_session(
                    backend.as_ref(),
                    &descriptor,
                    profile.as_ref(),
                    open_format.as_ref(),
                ) {
                    Ok((s, errors)) => {
                        open_errors = errors;
                        s
                    }
                    Err(e) => return (Err(e), None, Vec::new(), false),
                },
            };
            match f(session.as_mut(), warm) {
                Ok((value, settled_after)) => {
                    if warm_cap == 0 {
                        restore_continuous_modes(session.as_mut(), &pinned_for_close);
                        let _ = session.close();
                        (Ok((value, settled_after)), None, open_errors, settled_after)
                    } else {
                        (
                            Ok((value, settled_after)),
                            Some(session),
                            open_errors,
                            settled_after,
                        )
                    }
                }
                Err(e) if keep_session_on_error(&e) => {
                    // Transient failure: keep the handle and discard queued
                    // frames. A pre-mutation validation error leaves the
                    // settled state intact; a grab/backend failure does not.
                    let _ = session.flush();
                    let settled_after = warm && error_preserves_settled(&e);
                    if warm_cap == 0 {
                        restore_continuous_modes(session.as_mut(), &pinned_for_close);
                        let _ = session.close();
                        (Err(e), None, open_errors, false)
                    } else {
                        (Err(e), Some(session), open_errors, settled_after)
                    }
                }
                Err(e) => {
                    restore_continuous_modes(session.as_mut(), &pinned_for_close);
                    let _ = session.close();
                    (Err(e), None, open_errors, false)
                }
            }
        })
        .await;

        let (value_result, session, open_errors, settled_on_error): CaptureTaskResult<T> =
            match joined {
                Ok(outcome) => outcome,
                Err(e) => (
                    Err(Error::Backend(format!("capture task panicked: {e}"))),
                    None,
                    Vec::new(),
                    false,
                ),
            };

        let mut evicted: Option<(String, Box<dyn CameraSession + Send>, Reservation)> = None;
        let out = {
            let mut state = self.state();
            if !open_errors.is_empty() {
                state.open_errors.insert(entry.name.clone(), open_errors);
            }
            let settled_after = value_result
                .as_ref()
                .ok()
                .map(|(_, settled)| *settled)
                .unwrap_or(settled_on_error);
            if let Some(s) = session {
                state.sessions.insert(
                    entry.name.clone(),
                    SessionEntry {
                        session: s,
                        opened_at: Instant::now(),
                        settled: settled_after,
                    },
                );
                while state.sessions.len() > warm_cap {
                    let victim = state
                        .sessions
                        .iter()
                        .min_by_key(|(_, e)| e.opened_at)
                        .map(|(k, _)| k.clone());
                    match victim {
                        Some(v) => {
                            if let Some(e) = state.sessions.remove(&v) {
                                state.busy.insert(v.clone());
                                state.in_flight += 1;
                                let reservation = Reservation::new(self.state.clone(), v.clone());
                                evicted = Some((v, e.session, reservation));
                            }
                        }
                        None => break,
                    }
                }
            }
            match value_result {
                Ok((value, _)) => Ok((value, warm)),
                Err(e) => {
                    if matches!(e, Error::DeviceOffline(_)) {
                        if let Some(c) = state.cameras.iter_mut().find(|c| c.name == entry.name) {
                            c.present = false;
                        }
                    }
                    if matches!(e, Error::TccDenied) {
                        // Permission is global: keep the camera entries and let
                        // a later refresh clear the flag when access is granted.
                        state.tcc_denied = true;
                    }
                    Err(e)
                }
            }
        };

        if let Some((name, s, reservation)) = evicted {
            let pinned = self.auto_modes_pinned(&name).await;
            let task_reservation = reservation.clone();
            // Best-effort close off the reactor; the task owns the reservation
            // until the device handle is actually closed.
            tokio::task::spawn_blocking(move || {
                let _task_reservation = task_reservation;
                let mut s = s;
                restore_continuous_modes(s.as_mut(), &pinned);
                let _ = s.close();
            });
        }
        out
    }

    /// Current format + full control state for a camera.
    pub async fn settings(
        &self,
        reference: &str,
    ) -> Result<(ActiveFormat, Vec<ControlDescriptor>)> {
        self.capture(reference, |s, _| Ok((s.active_format()?, s.controls()?)))
            .await
            .map(|(v, _)| v)
    }

    /// Apply controls; `persist` writes applied values to profiles.json.
    pub async fn set_settings(
        &self,
        reference: &str,
        controls: Vec<(String, ControlValue)>,
        persist: bool,
    ) -> Result<SettingsOutcome> {
        let (outcome, _) = self
            .capture_inner_settled(reference, None, move |s, warm| {
                let before = s.controls()?;
                let mut controls = controls;
                controls.sort_by_key(|(id, _)| control_order(id));
                let mut applied = Vec::new();
                let mut rejected = Vec::new();
                for (id, value) in &controls {
                    let old = before
                        .iter()
                        .find(|c| &c.id == id)
                        .and_then(|c| c.current.clone());
                    if old.as_ref() == Some(value) {
                        // Unchanged value: report the no-op, do not touch the
                        // device, and do not invalidate warmth.
                        applied.push(ControlChange {
                            id: id.clone(),
                            old,
                            new: value.clone(),
                        });
                        continue;
                    }
                    match s.set_control(id, value.clone()) {
                        Ok(()) => applied.push(ControlChange {
                            id: id.clone(),
                            old,
                            new: value.clone(),
                        }),
                        Err(e) => rejected.push(ControlRejection {
                            id: id.clone(),
                            code: e.code().to_string(),
                            message: e.to_string(),
                        }),
                    }
                }
                let unsettled = applied.iter().any(|c| {
                    c.old.as_ref() != Some(&c.new) && crate::backend::is_settle_affecting(&c.id)
                });
                // Commit the settled bit with the reinsert: no window where a
                // concurrent capture sees the old settled state.
                Ok((SettingsOutcome { applied, rejected }, warm && !unsettled))
            })
            .await?;

        let name = self.resolve(reference).await?.name;
        if persist && !outcome.applied.is_empty() {
            let values: Vec<(String, ControlValue)> = outcome
                .applied
                .iter()
                .map(|c| (c.id.clone(), c.new.clone()))
                .collect();
            self.persist_controls(&name, &values).await;
        }
        Ok(outcome)
    }

    /// Persist already-applied control values to `profiles.json` (best effort).
    /// Shared by `set_camera_settings(persist)` and `capture_photo(persist_controls)`.
    pub async fn persist_controls(&self, name: &str, controls: &[(String, ControlValue)]) {
        if controls.is_empty() {
            return;
        }
        let snapshot = {
            let mut profiles = self.profiles.lock().await;
            let Some(p) = profiles.get_mut(name) else {
                return;
            };
            for (id, value) in controls {
                p.controls.insert(id.clone(), value.clone());
            }
            (*profiles).clone()
        };
        self.save_profiles(snapshot).await;
    }

    /// Serialize profile saves and run them off the reactor.
    async fn save_profiles(&self, snapshot: Profiles) {
        let _guard = self.persist_lock.lock().await;
        let dir = self.cfg.config_dir.clone();
        match tokio::task::spawn_blocking(move || snapshot.save(&dir)).await {
            Ok(Err(e)) => tracing::warn!(error = %e, "could not persist profiles"),
            Err(e) => tracing::warn!(error = %e, "profile save task failed"),
            Ok(Ok(())) => {}
        }
    }

    /// Semantic label for a camera, when one is stored.
    pub async fn profile_label(&self, name: &str) -> Option<String> {
        let profiles = self.profiles.lock().await;
        profiles.get(name).and_then(|p| p.label.clone())
    }

    /// All stored labels, keyed by registry name.
    pub async fn profile_labels(&self) -> BTreeMap<String, String> {
        let profiles = self.profiles.lock().await;
        profiles
            .cameras
            .iter()
            .filter_map(|p| p.label.as_ref().map(|l| (p.name.clone(), l.clone())))
            .collect()
    }

    /// Set or clear a camera's semantic label. Creates the profile if this is
    /// the first write for that camera, then persists atomically.
    pub async fn set_label(
        &self,
        reference: &str,
        label: Option<String>,
    ) -> Result<Option<String>> {
        let summary = self.resolve(reference).await?;
        let label = label.and_then(|l| {
            let trimmed = l.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        let snapshot = {
            let mut profiles = self.profiles.lock().await;
            if let Some(p) = profiles.get_mut(&summary.name) {
                p.label = label.clone();
            } else {
                profiles.cameras.push(Profile {
                    name: summary.name.clone(),
                    backend: summary.backend,
                    unique_string: summary.unique_string,
                    last_index: Some(summary.index),
                    human_name: summary.human_name,
                    label: label.clone(),
                    format: None,
                    controls: Default::default(),
                });
            }
            (*profiles).clone()
        };
        self.save_profiles(snapshot).await;
        Ok(label)
    }

    /// Persisted control values for a camera (empty when none are stored).
    pub async fn profile_controls(&self, name: &str) -> BTreeMap<String, ControlValue> {
        let profiles = self.profiles.lock().await;
        profiles
            .get(name)
            .map(|p| p.controls.clone())
            .unwrap_or_default()
    }

    /// Auto modes the persisted profile pins. Cold convergence and close leave
    /// these alone; everything else is restored to continuous.
    pub async fn auto_modes_pinned(&self, name: &str) -> Vec<String> {
        let profiles = self.profiles.lock().await;
        profiles
            .get(name)
            .map(|p| pinned_auto_modes(p.controls.keys().map(String::as_str)))
            .unwrap_or_default()
    }

    /// Persisted controls rejected when this camera was last opened. One-shot:
    /// the caller reports them and the next open starts clean.
    pub fn take_apply_errors(&self, name: &str) -> Vec<ControlRejection> {
        let mut state = self.state();
        state.open_errors.remove(name).unwrap_or_default()
    }

    /// Close a camera's warm session. Idempotent: closing a non-open camera
    /// succeeds with `was_warm = false`.
    pub async fn close(&self, reference: &str) -> Result<(bool, bool)> {
        let name = self.resolve(reference).await?.name;
        let pinned = self.auto_modes_pinned(&name).await;
        let (session, reservation) = {
            let mut state = self.state();
            if state.busy.contains(&name) {
                return Err(Error::DeviceBusy(format!(
                    "'{name}' has a capture in flight"
                )));
            }
            state.busy.insert(name.clone());
            state.in_flight += 1;
            let reservation = Reservation::new(self.state.clone(), name.clone());
            (state.sessions.remove(&name), reservation)
        };
        match session {
            Some(entry) => {
                let task_reservation = reservation.clone();
                tokio::task::spawn_blocking(move || {
                    let _task_reservation = task_reservation;
                    let mut s = entry.session;
                    restore_continuous_modes(s.as_mut(), &pinned);
                    s.close()
                })
                .await
                .map_err(|e| Error::Backend(format!("close task: {e}")))??;
                Ok((true, true))
            }
            None => Ok((true, false)),
        }
    }

    fn resolve_locked<'a>(&self, state: &'a State, reference: &str) -> Result<&'a CameraEntry> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(Error::InvalidParam("empty camera reference".into()));
        }
        if state.tcc_denied {
            return Err(Error::TccDenied);
        }
        if let Some(e) = state
            .cameras
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(reference))
        {
            return Ok(e);
        }
        if let Some(e) = state.cameras.iter().find(|c| {
            c.descriptor
                .unique_string
                .as_deref()
                .is_some_and(|u| u.eq_ignore_ascii_case(reference))
        }) {
            return Ok(e);
        }
        // Numeric references are indices, tried before the human-name substring
        // match so `"0"` cannot be shadowed by a name containing a zero.
        if let Ok(idx) = reference.parse::<u32>() {
            if let Some(e) = state
                .cameras
                .iter()
                .find(|c| c.present && c.descriptor.index == idx)
            {
                return Ok(e);
            }
        }
        let lower = reference.to_lowercase();
        let hits: Vec<&CameraEntry> = state
            .cameras
            .iter()
            .filter(|c| c.descriptor.human_name.to_lowercase().contains(&lower))
            .collect();
        match hits.len() {
            1 => return Ok(hits[0]),
            0 => {}
            _ => {
                let names: Vec<&str> = hits.iter().map(|c| c.name.as_str()).collect();
                return Err(Error::InvalidParam(format!(
                    "camera reference '{reference}' is ambiguous; candidates: {}",
                    names.join(", ")
                )));
            }
        }
        Err(Error::NotFound(reference.to_string()))
    }

    fn summary(state: &State, entry: &CameraEntry) -> CameraSummary {
        let status = if !entry.present {
            CameraStatus::Offline
        } else if state.sessions.contains_key(&entry.name) || state.busy.contains(&entry.name) {
            // A capture takes its session out of the map; report the camera as
            // open while it is in flight rather than "closed".
            CameraStatus::Open
        } else {
            CameraStatus::Closed
        };
        CameraSummary {
            name: entry.name.clone(),
            human_name: entry.descriptor.human_name.clone(),
            backend: entry.descriptor.backend.clone(),
            unique_string: entry.descriptor.unique_string.clone(),
            index: entry.descriptor.index,
            status,
        }
    }
}

fn open_session(
    backend: &dyn CameraBackend,
    d: &CameraDescriptor,
    profile: Option<&Profile>,
    format: Option<&FormatRequest>,
) -> Result<(Box<dyn CameraSession + Send>, Vec<ControlRejection>)> {
    // A caller-provided format wins over the persisted profile so a cold
    // capture does not open at the profile format and immediately rebuild.
    let fmt = format.or_else(|| profile.and_then(|p| p.format.as_ref()));
    let mut session = backend.open(d, fmt)?;
    let mut errors = Vec::new();
    if let Some(p) = profile {
        for (id, value) in &p.controls {
            if let Err(e) = session.set_control(id, value.clone()) {
                tracing::warn!(
                    camera = %d.human_name,
                    control = %id,
                    error = %e,
                    "persisted control rejected on open"
                );
                errors.push(ControlRejection {
                    id: id.clone(),
                    code: e.code().to_string(),
                    message: e.to_string(),
                });
            }
        }
    }
    Ok((session, errors))
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("camera");
    }
    out
}

fn unique_slug(human_name: &str, profiles: &Profiles) -> String {
    let base = slugify(human_name);
    let taken = |n: &str| {
        profiles
            .cameras
            .iter()
            .any(|p| p.name.eq_ignore_ascii_case(n))
    };
    if !taken(&base) {
        return base;
    }
    let mut i = 2;
    loop {
        let candidate = format!("{base}-{i}");
        if !taken(&candidate) {
            return candidate;
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("webcam-mcp-registry-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    async fn registry(tag: &str) -> (Registry, Arc<MockBackend>) {
        let backend = Arc::new(MockBackend::new());
        let reg = Registry::new(
            backend.clone(),
            RegistryConfig::with_config_dir(temp_dir(tag)),
        );
        reg.refresh().await.unwrap();
        (reg, backend)
    }

    #[tokio::test]
    async fn refresh_names_cameras() {
        let (reg, _) = registry("names").await;
        let list = reg.list().await;
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|c| c.name == "macbook-pro-camera"));
        assert!(list.iter().any(|c| c.name == "emeet-smartcam-s600"));
        assert!(list.iter().all(|c| c.status == CameraStatus::Closed));
    }

    #[tokio::test]
    async fn resolve_orders() {
        let (reg, _) = registry("resolve").await;
        // Unique string from the mock descriptors.
        assert_eq!(
            reg.resolve("s600-0x143100328f00e6").await.unwrap().name,
            "emeet-smartcam-s600"
        );
        // Unambiguous human-name substring.
        assert_eq!(
            reg.resolve("EMEET").await.unwrap().name,
            "emeet-smartcam-s600"
        );
        // Index (present camera).
        assert_eq!(reg.resolve("1").await.unwrap().name, "emeet-smartcam-s600");
        assert!(matches!(reg.resolve("nope").await, Err(Error::NotFound(_))));
        assert!(matches!(reg.resolve("").await, Err(Error::InvalidParam(_))));
    }

    #[tokio::test]
    async fn labels_resolve_cameras() {
        let (reg, _) = registry("label-resolve").await;
        reg.set_label("s600", Some("door".into())).await.unwrap();
        assert_eq!(
            reg.resolve("door").await.unwrap().name,
            "emeet-smartcam-s600"
        );
        assert_eq!(
            reg.resolve("DOOR").await.unwrap().name,
            "emeet-smartcam-s600"
        );

        reg.set_label("macbook-pro-camera", Some("door".into()))
            .await
            .unwrap();
        assert!(matches!(
            reg.resolve("door").await,
            Err(Error::InvalidParam(_))
        ));
    }

    #[tokio::test]
    async fn warm_reuse_opens_once() {
        let (reg, backend) = registry("warm").await;
        // The first call settles the session; the second must reuse it.
        let (_, warm1) = reg
            .capture_settling("macbook-pro-camera", |s, _| s.active_format())
            .await
            .unwrap();
        let (_, warm2) = reg
            .capture("macbook-pro-camera", |s, _| s.active_format())
            .await
            .unwrap();
        assert!(!warm1);
        assert!(warm2);
        assert_eq!(*backend.open_count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn pre_mutation_error_keeps_the_session_settled() {
        let (reg, backend) = registry("error-warm").await;
        reg.capture_settling("s600", |s, _| s.active_format())
            .await
            .unwrap();
        let err = reg
            .capture_settling("s600", |_, _| -> Result<()> {
                Err(Error::NotSupportedByCamera {
                    control: "format".into(),
                    reason: "bad request".into(),
                })
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotSupportedByCamera { .. }));
        let (_, warm) = reg.capture("s600", |s, _| s.active_format()).await.unwrap();
        assert!(warm, "a validation error must not cool a warm session");
        assert_eq!(*backend.open_count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn grab_error_cools_the_session() {
        let (reg, _) = registry("error-cold").await;
        reg.capture_settling("s600", |s, _| s.active_format())
            .await
            .unwrap();
        let err = reg
            .capture_settling("s600", |_, _| -> Result<()> { Err(Error::GrabTimeout) })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::GrabTimeout));
        let (_, warm) = reg.capture("s600", |s, _| s.active_format()).await.unwrap();
        assert!(!warm, "a grab failure must force a re-settle");
    }

    #[tokio::test]
    async fn one_in_flight_per_camera() {
        let (reg, _) = registry("busy").await;
        let (a, b) = tokio::join!(
            reg.capture("s600", |s, _| {
                std::thread::sleep(std::time::Duration::from_millis(150));
                s.active_format()
            }),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                reg.capture("s600", |s, _| s.active_format()).await
            }
        );
        assert!(a.is_ok());
        assert!(matches!(b, Err(Error::DeviceBusy(_))));
    }

    #[tokio::test]
    async fn global_in_flight_cap() {
        let backend = Arc::new(MockBackend::new());
        let cfg = RegistryConfig {
            config_dir: temp_dir("cap"),
            warm_cap: 4,
            max_in_flight: 1,
            refresh_throttle: Duration::ZERO,
        };
        let reg = Registry::new(backend, cfg);
        reg.refresh().await.unwrap();
        let (a, b) = tokio::join!(
            reg.capture("macbook-pro-camera", |s, _| {
                std::thread::sleep(std::time::Duration::from_millis(150));
                s.active_format()
            }),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                reg.capture("emeet", |s, _| s.active_format()).await
            }
        );
        assert!(a.is_ok());
        assert!(matches!(b, Err(Error::DeviceBusy(_))));
    }

    #[tokio::test]
    async fn offline_on_open_marks_camera() {
        let mut backend = MockBackend::new();
        backend.fail_open_with = Some(Error::DeviceOffline("gone".into()));
        let backend = Arc::new(backend);
        let reg = Registry::new(
            backend,
            RegistryConfig::with_config_dir(temp_dir("offline")),
        );
        reg.refresh().await.unwrap();
        let err = reg
            .capture("macbook-pro-camera", |s, _| s.active_format())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::DeviceOffline(_)));
        let list = reg.list().await;
        assert_eq!(
            list.iter()
                .find(|c| c.name == "macbook-pro-camera")
                .unwrap()
                .status,
            CameraStatus::Offline
        );
    }

    #[tokio::test]
    async fn set_settings_roundtrip_and_persist() {
        let (reg, _) = registry("settings").await;
        let outcome = reg
            .set_settings(
                "s600",
                vec![
                    ("brightness".into(), ControlValue::Int(70)),
                    ("nonexistent".into(), ControlValue::Bool(true)),
                ],
                true,
            )
            .await
            .unwrap();
        assert_eq!(outcome.applied.len(), 1);
        assert_eq!(outcome.applied[0].old, Some(ControlValue::Int(50)));
        assert_eq!(outcome.rejected.len(), 1);
        assert_eq!(outcome.rejected[0].code, "not_supported_by_camera");

        // Persisted to disk.
        let profiles = Profiles::load(&reg.cfg.config_dir);
        assert_eq!(
            profiles
                .get("emeet-smartcam-s600")
                .unwrap()
                .controls
                .get("brightness"),
            Some(&ControlValue::Int(70))
        );

        // Re-applied on open in a fresh registry.
        let reg2 = Registry::new(
            Arc::new(MockBackend::new()),
            RegistryConfig::with_config_dir(reg.cfg.config_dir.clone()),
        );
        reg2.refresh().await.unwrap();
        let (_, controls) = reg2.settings("s600").await.unwrap();
        assert_eq!(
            controls
                .iter()
                .find(|c| c.id == "brightness")
                .unwrap()
                .current,
            Some(ControlValue::Int(70))
        );
        let _ = std::fs::remove_dir_all(&reg.cfg.config_dir);
    }

    #[tokio::test]
    async fn close_is_idempotent() {
        let (reg, _) = registry("close").await;
        assert_eq!(
            reg.close("macbook-pro-camera").await.unwrap(),
            (true, false)
        );
        reg.capture("macbook-pro-camera", |s, _| s.active_format())
            .await
            .unwrap();
        assert_eq!(reg.close("macbook-pro-camera").await.unwrap(), (true, true));
        assert_eq!(
            reg.close("macbook-pro-camera").await.unwrap(),
            (true, false)
        );
    }

    #[tokio::test]
    async fn set_settings_noop_keeps_the_session_settled() {
        let (reg, backend) = registry("settings-noop").await;
        reg.capture_settling("s600", |s, _| s.active_format())
            .await
            .unwrap();
        reg.set_settings(
            "s600",
            vec![("focus_auto".into(), ControlValue::Bool(false))],
            false,
        )
        .await
        .unwrap();
        // Re-settle after the real change.
        reg.capture_settling("s600", |s, _| s.active_format())
            .await
            .unwrap();

        let writes_before = backend.ledger.lock().unwrap().writes.len();
        reg.set_settings(
            "s600",
            vec![("focus_auto".into(), ControlValue::Bool(false))],
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            backend.ledger.lock().unwrap().writes.len(),
            writes_before,
            "an unchanged set_settings value must not touch the device"
        );

        let (_, warm) = reg.capture("s600", |s, _| s.active_format()).await.unwrap();
        assert!(warm, "a no-op set_settings must not invalidate warmth");
    }

    #[tokio::test]
    async fn close_restores_continuous_modes() {
        let (reg, backend) = registry("restore").await;
        reg.capture_settling("macbook-pro-camera", |s, _| {
            s.set_control("exposure_auto", ControlValue::Bool(false))?;
            s.set_control("focus_auto", ControlValue::Bool(false))?;
            s.active_format()
        })
        .await
        .unwrap();
        reg.close("macbook-pro-camera").await.unwrap();

        let ledger = backend.ledger.lock().unwrap();
        let closed = ledger.closed_controls.last().expect("close snapshot");
        let current = |id: &str| {
            closed
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.current.clone())
        };
        assert_eq!(current("exposure_auto"), Some(ControlValue::Bool(true)));
        assert_eq!(current("focus_auto"), Some(ControlValue::Bool(true)));
    }

    #[tokio::test]
    async fn close_respects_profile_pinned_modes() {
        let (reg, backend) = registry("restore-pin").await;
        reg.set_settings(
            "s600",
            vec![("exposure_auto".into(), ControlValue::Bool(false))],
            true,
        )
        .await
        .unwrap();
        reg.close("s600").await.unwrap();

        let ledger = backend.ledger.lock().unwrap();
        let closed = ledger.closed_controls.last().expect("close snapshot");
        let current = |id: &str| {
            closed
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.current.clone())
        };
        assert_eq!(
            current("exposure_auto"),
            Some(ControlValue::Bool(false)),
            "a profile-pinned exposure lock must survive close"
        );
        assert_eq!(current("focus_auto"), Some(ControlValue::Bool(true)));
    }

    /// Eviction closes the victim off the reactor while its reservation keeps
    /// the name busy. A capture racing that close gets `device_busy`; retry
    /// briefly until the close task releases it.
    async fn capture_when_free(reg: &Registry, name: &str) -> (ActiveFormat, bool) {
        for _ in 0..100 {
            match reg.capture(name, |s, _| s.active_format()).await {
                Ok(v) => return v,
                Err(Error::DeviceBusy(_)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await
                }
                Err(e) => panic!("capture {name} failed: {e}"),
            }
        }
        panic!("{name} stayed busy after eviction");
    }

    #[tokio::test]
    async fn ensure_ready_times_out_then_recovers() {
        let mut backend = MockBackend::new();
        backend.list_delay = Some(Duration::from_millis(200));
        let backend = Arc::new(backend);
        let reg = Arc::new(Registry::new(
            backend,
            RegistryConfig::with_config_dir(temp_dir("ready-late")),
        ));
        let refresh = reg.clone();
        tokio::spawn(async move {
            let _ = refresh.refresh().await;
        });

        let err = reg
            .ensure_ready(Duration::from_millis(20))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "tcc_pending");
        tokio::time::sleep(Duration::from_millis(250)).await;
        reg.ensure_ready(Duration::from_millis(100))
            .await
            .expect("a later grant/enumeration recovers without restart");
    }

    #[tokio::test]
    async fn non_tcc_enumeration_failure_leaves_the_registry_usable() {
        let backend = MockBackend::new();
        *backend.fail_list_with.lock().unwrap() = Some(Error::Backend("enumeration failed".into()));
        let backend = Arc::new(backend);
        let reg = Registry::new(
            backend,
            RegistryConfig::with_config_dir(temp_dir("ready-fail")),
        );
        let err = reg.refresh().await.unwrap_err();
        assert_eq!(err.code(), "backend_error");
        let err = reg
            .ensure_ready(Duration::from_millis(10))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "backend_error");
        assert!(reg.list().await.is_empty());
    }

    #[tokio::test]
    async fn permission_denial_then_grant_recovers() {
        let backend = Arc::new(MockBackend::new());
        *backend.fail_list_with.lock().unwrap() = Some(Error::TccDenied);
        let mut cfg = RegistryConfig::with_config_dir(temp_dir("tcc-recover"));
        cfg.refresh_throttle = Duration::ZERO;
        let reg = Registry::new(backend.clone(), cfg);

        reg.refresh().await.unwrap();
        assert!(reg.tcc_denied().await);
        assert!(reg.list().await.is_empty());

        *backend.fail_list_with.lock().unwrap() = None;
        reg.refresh().await.unwrap();
        assert!(!reg.tcc_denied().await, "a grant must clear the denial");
        assert!(!reg.list().await.is_empty());
    }

    #[tokio::test]
    async fn replug_recovers_through_resolve() {
        let backend = Arc::new(MockBackend::new());
        let mut cfg = RegistryConfig::with_config_dir(temp_dir("replug"));
        cfg.refresh_throttle = Duration::ZERO;
        let reg = Registry::new(backend.clone(), cfg);
        reg.refresh().await.unwrap();
        let name = "emeet-smartcam-s600";
        assert_ne!(
            reg.resolve(name).await.unwrap().status,
            CameraStatus::Offline
        );

        *backend.descriptors_override.lock().unwrap() = Some(Vec::new());
        reg.refresh_throttled().await;
        assert_eq!(
            reg.resolve(name).await.unwrap().status,
            CameraStatus::Offline
        );

        *backend.descriptors_override.lock().unwrap() = None;
        assert_ne!(
            reg.resolve(name).await.unwrap().status,
            CameraStatus::Offline,
            "resolve must refresh an offline camera and see the replug"
        );
    }

    #[tokio::test]
    async fn transient_grab_timeout_keeps_the_session() {
        let (reg, backend) = registry("transient").await;
        let err = reg
            .capture("s600", |_, _| Err::<(), Error>(Error::GrabTimeout))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "grab_timeout");

        let (_, warm) = reg
            .capture("s600", |s, warm| {
                assert!(!warm, "a kept session is unsettled, not warm");
                s.active_format()
            })
            .await
            .unwrap();
        assert!(!warm);
        assert_eq!(
            *backend.open_count.lock().unwrap(),
            1,
            "a transient error must keep the warm handle, not reopen"
        );
    }

    #[tokio::test]
    async fn close_during_capture_is_busy() {
        let (reg, _) = registry("close-busy").await;
        let reg = Arc::new(reg);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let r2 = reg.clone();
        let handle = tokio::spawn(async move {
            r2.capture("s600", move |s, _| {
                let _ = started_tx.send(());
                release_rx.recv().expect("release capture");
                s.active_format()
            })
            .await
        });
        started_rx.await.expect("capture started");
        assert!(matches!(reg.close("s600").await, Err(Error::DeviceBusy(_))));
        release_tx.send(()).unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(reg.close("s600").await.unwrap(), (true, true));
    }

    #[tokio::test]
    async fn dropped_future_releases_the_reservation() {
        let (reg, _) = registry("dropped").await;
        let reg = Arc::new(reg);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let r2 = reg.clone();
        let handle = tokio::spawn(async move {
            r2.capture("s600", move |s, _| {
                let _ = started_tx.send(());
                release_rx.recv().expect("release capture");
                s.active_format()
            })
            .await
        });
        started_rx.await.expect("capture started");

        // Drop the async future while the blocking task still runs. The task
        // clone must keep the camera reserved until it really finishes.
        handle.abort();
        let _ = handle.await;
        assert!(matches!(
            reg.capture("s600", |s, _| s.active_format()).await,
            Err(Error::DeviceBusy(_))
        ));

        release_tx.send(()).unwrap();
        for _ in 0..100 {
            match reg.capture("s600", |s, _| s.active_format()).await {
                Ok(_) => return,
                Err(Error::DeviceBusy(_)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await
                }
                Err(e) => panic!("capture after release failed: {e}"),
            }
        }
        panic!("the reservation never released");
    }

    #[tokio::test]
    async fn eviction_respects_warm_cap() {
        let backend = Arc::new(MockBackend::new());
        let cfg = RegistryConfig {
            config_dir: temp_dir("evict"),
            warm_cap: 1,
            max_in_flight: 4,
            refresh_throttle: Duration::ZERO,
        };
        let reg = Registry::new(backend.clone(), cfg);
        reg.refresh().await.unwrap();
        reg.capture("macbook-pro-camera", |s, _| s.active_format())
            .await
            .unwrap();
        reg.capture("emeet", |s, _| s.active_format())
            .await
            .unwrap();
        // built-in was evicted, so capturing it again must re-open (after the
        // eviction close releases its reservation).
        capture_when_free(&reg, "macbook-pro-camera").await;
        assert_eq!(*backend.open_count.lock().unwrap(), 3);
    }
}
