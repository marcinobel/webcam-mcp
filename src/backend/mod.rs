//! Backend abstraction contract (plan §4).
//!
//! All methods are **synchronous by design**: tool handlers run them inside
//! `tokio::task::spawn_blocking` per the §5 execution model. No `#[async_trait]`,
//! no async methods in these traits.
//!
//! This module also owns the **single error vocabulary** (`Error` + `Error::code`)
//! that every tool rejection and failure maps to (plan §4, §6).

pub mod mock;
pub mod nokhwa;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, Error>;

/// The single error enum for the whole server (plan §4, §6).
///
/// Every tool's rejections and failures use this vocabulary — codes are stable,
/// machine-readable strings surfaced in `structuredContent` and CLI output.
/// Do not add tool-specific error types elsewhere.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// Unknown camera reference (registry name, unique string, name match, index).
    #[error("camera not found: {0}")]
    NotFound(String),
    /// The camera itself does not support this control/feature.
    #[error("control '{control}' not supported by this camera: {reason}")]
    NotSupportedByCamera { control: String, reason: String },
    /// The camera may support it, but the backend does not expose it (yet).
    #[error("backend does not expose '{feature}'")]
    NotExposedByBackend { feature: String },
    /// Numeric value outside the control's advertised range.
    #[error("value {value} for '{control}' out of range {range}")]
    OutOfRange {
        control: String,
        value: String,
        range: String,
    },
    /// Bad parameter at the schema boundary (out-of-bounds value, unknown field).
    #[error("invalid parameter: {0}")]
    InvalidParam(String),
    /// Camera was present but is gone (unplug, bus reset).
    #[error("camera offline: {0}")]
    DeviceOffline(String),
    /// In-flight cap reached (one capture per camera, global cap 4 — plan §5).
    #[error("camera busy: {0}")]
    DeviceBusy(String),
    /// Cooperative deadline elapsed waiting for a fresh frame (plan §7 step 4).
    #[error("timed out waiting for a fresh frame")]
    GrabTimeout,
    /// The frame delivered by the device is older than the freshness budget.
    #[error("device delivered a stale frame")]
    StaleFrame,
    /// The delivered frame's dimensions do not match the active format.
    #[error("frame {frame} does not match the active format {active}")]
    FrameFormatMismatch { frame: String, active: String },
    /// macOS TCC camera permission denied for the responsible process (plan §8).
    #[error("macOS camera permission (TCC) denied for this process")]
    TccDenied,
    /// Startup enumeration is still waiting for the permission prompt/answer.
    #[error("camera permission/enumeration is still pending")]
    TccPending,
    /// Another process holds this config directory's advisory lock.
    #[error("config directory is in use by another process: {0}")]
    ConfigInUse(String),
    /// Anything else, with context. Never let a raw backend error escape unlabelled.
    #[error("backend error: {0}")]
    Backend(String),
}

impl Error {
    /// Stable machine-readable code (plan §4/§6 wire vocabulary).
    pub fn code(&self) -> &'static str {
        match self {
            Error::NotFound(_) => "not_found",
            Error::NotSupportedByCamera { .. } => "not_supported_by_camera",
            Error::NotExposedByBackend { .. } => "not_exposed_by_backend",
            Error::OutOfRange { .. } => "out_of_range",
            Error::InvalidParam(_) => "invalid_param",
            Error::DeviceOffline(_) => "device_offline",
            Error::DeviceBusy(_) => "device_busy",
            Error::GrabTimeout => "grab_timeout",
            Error::StaleFrame => "stale_frame",
            Error::FrameFormatMismatch { .. } => "frame_format_mismatch",
            Error::TccDenied => "tcc_denied",
            Error::TccPending => "tcc_pending",
            Error::ConfigInUse(_) => "config_in_use",
            Error::Backend(_) => "backend_error",
        }
    }
}

/// Tool-facing control value (plan §4). schemars emits the tool input schema
/// from this; the CLI parses `key=value` against the same type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ControlValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl std::fmt::Display for ControlValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ControlValue::Bool(b) => write!(f, "{b}"),
            ControlValue::Int(i) => write!(f, "{i}"),
            ControlValue::Float(x) => write!(f, "{x}"),
            ControlValue::Str(s) => write!(f, "{s}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub enum ValueType {
    Bool,
    Int,
    Float,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Range {
    pub min: f64,
    pub max: f64,
    pub step: Option<f64>,
}

/// What a camera exposes for one control (plan §4 `ControlState`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ControlDescriptor {
    /// Tool-facing snake_case name (`brightness`, `focus_auto`, ...).
    pub id: String,
    pub label: String,
    pub value_type: ValueType,
    pub range: Option<Range>,
    pub default: Option<ControlValue>,
    pub auto_supported: bool,
    pub manual_supported: bool,
    pub current: Option<ControlValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FormatDescriptor {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// FourCC string as reported by the backend, e.g. `"YUY2"`, `"MJPG"`, `"I420"`.
    pub fourcc: String,
}

/// Partial format request — fields left `None` are chosen by the backend.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FormatRequest {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub fourcc: Option<String>,
}

/// The format actually in effect — the device is the source of truth
/// (plan §7: sessions reset `activeFormat`; never assume the request stuck).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ActiveFormat {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// True when `fps` is the advertised/format rate rather than a verified
    /// device duration (plan §6: never present a guess as measured).
    #[serde(default)]
    pub fps_estimated: bool,
    pub fourcc: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Capabilities {
    pub formats: Vec<FormatDescriptor>,
    pub controls: Vec<ControlDescriptor>,
}

/// Raw enumeration result (plan §4 `CameraDescriptor`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CameraDescriptor {
    /// Backend id: `"nokhwa-avf"`, `"nokhwa-v4l2"`, `"mock"`, ...
    pub backend: String,
    pub index: u32,
    /// Population is backend-dependent — never assume (plan §5 day-1 probe).
    pub unique_string: Option<String>,
    pub human_name: String,
}

/// One video recording request. The session writes the MP4 to `path`; the
/// registry keeps the camera reserved for the whole recording.
#[derive(Debug, Clone)]
pub struct VideoRequest {
    pub path: PathBuf,
    pub duration: Duration,
    /// Convergence before the first recorded frame.
    pub settle: Duration,
    pub lock_exposure: bool,
}

/// Metadata read back from the finalized MP4.
#[derive(Debug, Clone)]
pub struct VideoRecording {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Whether the session was warm when recording started.
    pub warm: bool,
    /// Whether exposure was locked by this recording.
    pub exposure_locked: bool,
    /// Why the lock did not apply, when it was requested but failed.
    pub exposure_lock_reason: Option<String>,
}

/// One captured frame.
///
/// `timestamp` is the wall-clock capture instant where the backend provides a
/// real PTS (the vendored macOS bindings do); `captured_at` is always the
/// wrapper's decode time. The pipeline rejects frames whose `timestamp` is
/// older than `SettleConfig::max_frame_age`.
#[derive(Debug, Clone)]
pub struct Frame {
    /// RGB24, row-major, `width * height * 3` bytes.
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub captured_at: Instant,
    pub timestamp: Option<Instant>,
}

/// Controls whose change invalidates a settled session: focus/exposure/zoom
/// move the lens or the auto-exposure loop, white balance changes the color
/// pipeline. Used by the pipeline and by `set_camera_settings`.
pub fn is_settle_affecting(id: &str) -> bool {
    matches!(id, "zoom_digital" | "whitebalance_auto")
        || id.starts_with("focus")
        || id.starts_with("exposure")
}

/// Canonical FourCC for comparisons: requests accept the common aliases
/// (`MJPG`, `YUY2`) while devices report the canonical form (`MJPEG`, `YUYV`).
fn canonical_fourcc(s: &str) -> String {
    match s.to_ascii_uppercase().as_str() {
        "MJPG" | "MJPEG" => "MJPEG".into(),
        "YUY2" | "YUYV" => "YUYV".into(),
        "GRAY" | "GREY" => "GRAY".into(),
        other => other.to_string(),
    }
}

/// True when a format request is already satisfied by the active format.
///
/// Used by the pipeline's warm check: a repeated request must not force a
/// rebuild just because the device promoted the frame rate or reports a
/// canonical FourCC. Fields left `None` are wildcards.
pub fn format_request_matches(req: &FormatRequest, current: &ActiveFormat) -> bool {
    req.width.is_none_or(|w| w == current.width)
        && req.height.is_none_or(|h| h == current.height)
        && req.fps.is_none_or(|f| (f - current.fps).abs() < 0.5)
        && req
            .fourcc
            .as_ref()
            .is_none_or(|fc| canonical_fourcc(fc) == canonical_fourcc(&current.fourcc))
}

/// True when two requests describe the same format constraints.
pub fn format_requests_equal(a: &FormatRequest, b: &FormatRequest) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.fps.map(f64::to_bits) == b.fps.map(f64::to_bits)
        && a.fourcc.as_deref().map(canonical_fourcc) == b.fourcc.as_deref().map(canonical_fourcc)
}

pub trait CameraBackend: Send + Sync {
    fn id(&self) -> &'static str;
    fn list(&self) -> Result<Vec<CameraDescriptor>>;
    fn capabilities(&self, d: &CameraDescriptor) -> Result<Capabilities>;
    fn open(
        &self,
        d: &CameraDescriptor,
        fmt: Option<&FormatRequest>,
    ) -> Result<Box<dyn CameraSession + Send>>;
}

/// An open camera session. `Send` (not `Sync`): ownership transfers into
/// `spawn_blocking` for the duration of a capture (plan §5 execution model).
pub trait CameraSession: Send {
    fn active_format(&mut self) -> Result<ActiveFormat>;
    fn controls(&mut self) -> Result<Vec<ControlDescriptor>>;
    /// Validate type + range against the advertised descriptor; reject honestly
    /// with the §4 error enum — never emulate silently (plan §6).
    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()>;
    /// Apply a format request and report what the device actually settled on.
    fn set_format(&mut self, f: &FormatRequest) -> Result<ActiveFormat>;
    /// True when this session already satisfies `f`, so a capture may take the
    /// warm path. Backends override this when they remember the applied request
    /// (the device may promote fps or report a canonical FourCC).
    fn format_satisfied(&mut self, f: &FormatRequest) -> Result<bool> {
        Ok(format_request_matches(f, &self.active_format()?))
    }
    /// Blocking grab. The pipeline (plan §7) owns retry/deadline policy around
    /// this call; implementations may do minimal per-call retries.
    fn grab(&mut self) -> Result<Frame>;
    /// Discard queued frames without converting them. The macOS queue holds
    /// one frame, so one raw read empties it and the next `grab` returns a
    /// newly delivered frame. Default: one grab.
    fn flush(&mut self) -> Result<()> {
        self.grab().map(|_| ())
    }
    /// Record a short MP4. The default is honest absence; the macOS backend
    /// opens a dedicated recording session after closing its warm session.
    fn record_video(&mut self, _req: &VideoRequest) -> Result<VideoRecording> {
        Err(Error::NotExposedByBackend {
            feature: "capture_video".into(),
        })
    }
    fn close(&mut self) -> Result<()>;
}
