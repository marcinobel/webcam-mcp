//! MCP tool input/output schemas (plan §6) — single source of truth for the
//! agent-facing surface. Handler modules deserialize inputs with these types
//! (rmcp `Parameters<T>`) and serialize outputs into `structuredContent`.
//!
//! Bounds are declared in the JSON schema (`#[schemars(range(..))]`) AND
//! enforced by `validate()` before any settle/device work starts —
//! out-of-bounds → `invalid_param` (plan §6).

use crate::backend::{
    ActiveFormat, ControlDescriptor, ControlValue, FormatDescriptor, FormatRequest,
};
use crate::imageio::{CaptureFile, Region};
use crate::registry::{CameraStatus, ControlChange, ControlRejection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const SETTLE_MS_DEFAULT: u64 = 4500;
pub const SETTLE_MS_MIN: u64 = 0;
pub const SETTLE_MS_MAX: u64 = 30_000;
pub const INLINE_WIDTH_DEFAULT: u32 = 1280;
pub const INLINE_WIDTH_MIN: u32 = 64;
pub const INLINE_WIDTH_MAX: u32 = 3_840;
pub const CONTROLS_MAX: usize = 32;
pub const FORMAT_MAX_DIM: u32 = 16_384;
pub const FORMAT_MAX_PIXELS: u64 = 8_192 * 8_192;
pub const FORMAT_FPS_MIN: f64 = 0.1;
pub const FORMAT_FPS_MAX: f64 = 240.0;
pub const CAMERA_REF_MAX: usize = 256;
pub const CONTROL_ID_MAX: usize = 64;
pub const CONTROL_STRING_MAX: usize = 1_024;
pub const FOURCC_MAX: usize = 8;
pub const CAPTURE_MANY_MAX: usize = 8;
pub const CAPTURE_SEQUENCE_MAX: u32 = 8;
pub const SEQUENCE_INTERVAL_MAX: u64 = 2_000;
pub const VIDEO_DURATION_DEFAULT: u64 = 3_000;
pub const VIDEO_DURATION_MIN: u64 = 500;
pub const VIDEO_DURATION_MAX: u64 = 30_000;
pub const VIDEO_FRAMES_DEFAULT: u32 = 3;
pub const VIDEO_FRAMES_MAX: u32 = 4;
pub const VIDEO_FRAME_WIDTH_DEFAULT: u32 = 640;
pub const LABEL_MAX: usize = 64;
pub const WAIT_TIMEOUT_DEFAULT: u64 = 10_000;
pub const WAIT_TIMEOUT_MAX: u64 = 60_000;
pub const WAIT_INTERVAL_DEFAULT: u64 = 500;
pub const WAIT_INTERVAL_MIN: u64 = 100;
pub const WAIT_THRESHOLD_DEFAULT: f64 = 0.02;
pub const CAPTURES_LIST_DEFAULT: u32 = 50;
pub const CAPTURES_LIST_MAX: u32 = 500;

fn invalid(msg: String) -> crate::backend::Error {
    crate::backend::Error::InvalidParam(msg)
}

fn default_settle_ms() -> Option<u64> {
    Some(SETTLE_MS_DEFAULT)
}

fn default_inline_width() -> Option<u32> {
    Some(INLINE_WIDTH_DEFAULT)
}

fn default_true() -> Option<bool> {
    Some(true)
}

fn default_false() -> Option<bool> {
    Some(false)
}

fn default_wait_timeout() -> Option<u64> {
    Some(WAIT_TIMEOUT_DEFAULT)
}

fn default_wait_interval() -> Option<u64> {
    Some(WAIT_INTERVAL_DEFAULT)
}

fn default_wait_threshold() -> Option<f64> {
    Some(WAIT_THRESHOLD_DEFAULT)
}

fn default_captures_limit() -> Option<u32> {
    Some(CAPTURES_LIST_DEFAULT)
}

fn default_wait_inline_width() -> Option<u32> {
    Some(640)
}

fn default_sequence_interval() -> Option<u64> {
    Some(0)
}

fn default_video_duration() -> Option<u64> {
    Some(VIDEO_DURATION_DEFAULT)
}

fn default_video_frames() -> Option<u32> {
    Some(VIDEO_FRAMES_DEFAULT)
}

fn default_video_frame_width() -> Option<u32> {
    Some(VIDEO_FRAME_WIDTH_DEFAULT)
}

fn validate_camera_ref(camera: &str) -> crate::backend::Result<()> {
    if camera.is_empty() || camera.len() > CAMERA_REF_MAX {
        return Err(invalid(format!(
            "camera reference must be 1..={CAMERA_REF_MAX} bytes, got {}",
            camera.len()
        )));
    }
    Ok(())
}

fn validate_controls(controls: &BTreeMap<String, ControlValue>) -> crate::backend::Result<()> {
    if controls.len() > CONTROLS_MAX {
        return Err(invalid(format!(
            "controls map has {} entries; max {CONTROLS_MAX}",
            controls.len()
        )));
    }
    for (id, value) in controls {
        if id.is_empty() || id.len() > CONTROL_ID_MAX {
            return Err(invalid(format!(
                "control id must be 1..={CONTROL_ID_MAX} bytes, got {id:?}"
            )));
        }
        if let ControlValue::Str(s) = value {
            if s.len() > CONTROL_STRING_MAX {
                return Err(invalid(format!(
                    "control '{id}' string value is {} bytes; max {CONTROL_STRING_MAX}",
                    s.len()
                )));
            }
        }
    }
    Ok(())
}

fn validate_format(format: Option<&FormatRequest>) -> crate::backend::Result<()> {
    let Some(f) = format else {
        return Ok(());
    };
    if let Some(w) = f.width {
        if !(1..=FORMAT_MAX_DIM).contains(&w) {
            return Err(invalid(format!(
                "format.width must be in [1, {FORMAT_MAX_DIM}], got {w}"
            )));
        }
    }
    if let Some(h) = f.height {
        if !(1..=FORMAT_MAX_DIM).contains(&h) {
            return Err(invalid(format!(
                "format.height must be in [1, {FORMAT_MAX_DIM}], got {h}"
            )));
        }
    }
    if let (Some(w), Some(h)) = (f.width, f.height) {
        let pixels = u64::from(w) * u64::from(h);
        if pixels > FORMAT_MAX_PIXELS {
            return Err(invalid(format!(
                "format {w}x{h} is {pixels} pixels; max {FORMAT_MAX_PIXELS} (8192x8192)"
            )));
        }
    }
    if let Some(fc) = &f.fourcc {
        if fc.is_empty() || fc.len() > FOURCC_MAX {
            return Err(invalid(format!(
                "format.fourcc must be 1..={FOURCC_MAX} bytes, got {fc:?}"
            )));
        }
    }
    if let Some(fps) = f.fps {
        if !fps.is_finite() || !(FORMAT_FPS_MIN..=FORMAT_FPS_MAX).contains(&fps) {
            return Err(invalid(format!(
                "format.fps must be a finite number in [{FORMAT_FPS_MIN}, {FORMAT_FPS_MAX}], got {fps}"
            )));
        }
    }
    Ok(())
}

fn validate_region(region: Option<Region>) -> crate::backend::Result<()> {
    let Some(r) = region else {
        return Ok(());
    };
    if r.width < 8 || r.height < 8 {
        return Err(invalid(format!(
            "region must be at least 8x8, got {}x{}",
            r.width, r.height
        )));
    }
    if r.width > FORMAT_MAX_DIM || r.height > FORMAT_MAX_DIM {
        return Err(invalid(format!(
            "region must be <= {FORMAT_MAX_DIM}x{FORMAT_MAX_DIM}"
        )));
    }
    if u64::from(r.x) + u64::from(r.width) > u64::from(FORMAT_MAX_DIM)
        || u64::from(r.y) + u64::from(r.height) > u64::from(FORMAT_MAX_DIM)
    {
        return Err(invalid(format!(
            "region x={} y={} {}x{} exceeds the maximum frame",
            r.x, r.y, r.width, r.height
        )));
    }
    Ok(())
}

fn validate_label(label: &str) -> crate::backend::Result<()> {
    if label.len() > LABEL_MAX {
        return Err(invalid(format!(
            "label must be <= {LABEL_MAX} bytes, got {}",
            label.len()
        )));
    }
    if label.chars().any(char::is_control) {
        return Err(invalid("label must not contain control characters".into()));
    }
    Ok(())
}

fn validate_settle(ms: Option<u64>) -> crate::backend::Result<()> {
    if let Some(ms) = ms {
        if !(SETTLE_MS_MIN..=SETTLE_MS_MAX).contains(&ms) {
            return Err(invalid(format!(
                "settle_ms must be in [{SETTLE_MS_MIN}, {SETTLE_MS_MAX}], got {ms}"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// list_cameras
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct ListCamerasArgs {}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CameraInfo {
    pub name: String,
    pub human_name: String,
    pub backend: String,
    pub unique_string: Option<String>,
    pub index: u32,
    pub status: CameraStatus,
    /// User-assigned semantic label, e.g. "door" or "3D printer".
    pub label: Option<String>,
    /// Supported formats sorted by pixel count descending (cap 8).
    pub formats_top: Vec<FormatDescriptor>,
    /// Total formats reported by the camera (may exceed `formats_top.len()`).
    pub formats_total: usize,
    /// True when `formats_top` omits formats.
    pub formats_truncated: bool,
    /// Control ids the camera exposes — honest capability reporting (plan §6).
    pub controls_supported: Vec<String>,
    /// Control ids that can actually be written (manual or auto).
    pub controls_writable: Vec<String>,
    /// Why the capability probe failed, when it did; empty lists then mean
    /// "unknown", not "none" (plan §6).
    pub capabilities_error: Option<String>,
    /// Identity/capability caveats, e.g. "no unique id; bound by name+index".
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ListCamerasOutput {
    pub cameras: Vec<CameraInfo>,
}

// ---------------------------------------------------------------------------
// open_camera
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct OpenCameraArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Requested format; omitted fields are chosen by the backend.
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Convergence time before the session is reported ready (default 4500 ms).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
}

impl OpenCameraArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        validate_settle(self.settle_ms)?;
        validate_format(self.format.as_ref())
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OpenCameraOutput {
    pub name: String,
    pub actual_format: ActiveFormat,
    pub settle_ms_used: u64,
    /// True when an already-open session was reused.
    pub warm: bool,
    pub controls_current: Vec<ControlDescriptor>,
    /// Persisted profile controls rejected when the session was opened.
    pub apply_errors: Vec<ControlRejection>,
}

// ---------------------------------------------------------------------------
// capture_photo
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CapturePhotoArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Requested format; omitted fields keep the current/backend choice.
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Controls to apply before settle (max 32 entries). Values: bool, integer, float, or string.
    #[serde(default)]
    pub controls: Option<BTreeMap<String, ControlValue>>,
    /// Persist applied control values to the camera profile (default false).
    #[serde(default)]
    pub persist_controls: bool,
    /// Lock exposure for the still (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub lock_exposure: Option<bool>,
    /// Convergence after open/format change (default 4500 ms; warm captures skip it).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Inline image width in px (default 1280; never upscales).
    #[serde(default)]
    #[schemars(default = "default_inline_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Save the full-resolution PNG under <config>/captures (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub save: Option<bool>,
    /// Include the inline JPEG in the response (default true). False returns
    /// metadata only; `save:false` separately stops the disk write.
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub inline: Option<bool>,
    /// Crop to this rectangle before encoding, saving, and computing metrics.
    #[serde(default)]
    pub region: Option<Region>,
}

impl CapturePhotoArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        validate_settle(self.settle_ms)?;
        validate_format(self.format.as_ref())?;
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        if let Some(c) = &self.controls {
            validate_controls(c)?;
        }
        validate_region(self.region)?;
        Ok(())
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(INLINE_WIDTH_DEFAULT)
    }

    pub fn effective_lock_exposure(&self) -> bool {
        self.lock_exposure.unwrap_or(true)
    }

    pub fn effective_save(&self) -> bool {
        self.save.unwrap_or(true)
    }

    pub fn effective_inline(&self) -> bool {
        self.inline.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RejectedControl {
    pub id: String,
    /// Stable error code from the single vocabulary (plan §4).
    pub code: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CapturePhotoOutput {
    pub camera: String,
    /// Full-resolution PNG path; present when `save` was true.
    pub file_path: Option<String>,
    pub saved: bool,
    pub actual_width: u32,
    pub actual_height: u32,
    /// Width of the delivered image after the optional region crop.
    pub output_width: u32,
    /// Height of the delivered image after the optional region crop.
    pub output_height: u32,
    /// Crop applied to the frame, echoed from the request.
    pub region: Option<Region>,
    pub fourcc: String,
    pub fps: f64,
    /// True when `fps` is the advertised/format rate, not a verified duration.
    pub fps_estimated: bool,
    /// Time spent in the settle/flush/grab pipeline, not the requested settle.
    pub settle_ms_used: u64,
    /// Age of the delivered frame from its device PTS, when available.
    pub frame_age_ms: Option<u64>,
    /// Mean luma of the delivered image, 0..=255.
    pub mean_luma: f64,
    /// Variance of the 3x3 Laplacian on luma; higher is sharper.
    pub sharpness: f64,
    /// True when an open session with an unchanged format was reused.
    pub warm: bool,
    /// Whether this call asked to lock exposure.
    pub exposure_lock_requested: bool,
    /// Whether the camera's exposure is currently locked.
    pub exposure_locked: bool,
    pub exposure_lock_reason: Option<String>,
    pub controls_applied: Vec<String>,
    pub controls_rejected: Vec<RejectedControl>,
    /// Persisted profile controls rejected when the session was opened.
    pub apply_errors: Vec<ControlRejection>,
    /// Inline JPEG width; 0 when `inline` was false.
    pub inline_width: u32,
    /// RFC 3339 UTC capture timestamp.
    pub timestamp: String,
    /// Backend provenance, e.g. "nokhwa-avf".
    pub source: String,
}

// ---------------------------------------------------------------------------
// capture_many
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CaptureManyArgs {
    /// Cameras to capture, 1..=8 unique references.
    pub cameras: Vec<String>,
    /// Shared requested format; omitted fields keep each camera's current/backend choice.
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Shared controls to apply to every camera (max 32 entries).
    #[serde(default)]
    pub controls: Option<BTreeMap<String, ControlValue>>,
    /// Persist applied control values to each camera profile (default false).
    #[serde(default)]
    pub persist_controls: bool,
    /// Lock exposure for every still (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub lock_exposure: Option<bool>,
    /// Convergence after open/format change (default 4500 ms; warm captures skip it).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Inline image width in px (default 1280; never upscales).
    #[serde(default)]
    #[schemars(default = "default_inline_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Save a full-resolution PNG per camera (default false for a batch).
    #[serde(default)]
    #[schemars(default = "default_false")]
    pub save: Option<bool>,
    /// Include inline JPEGs (default true). At most four images are attached;
    /// the rest are metadata-only so a vision model is not overloaded.
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub inline: Option<bool>,
    /// Shared crop rectangle applied to every camera.
    #[serde(default)]
    pub region: Option<Region>,
}

impl CaptureManyArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        if self.cameras.is_empty() || self.cameras.len() > CAPTURE_MANY_MAX {
            return Err(invalid(format!(
                "cameras must contain 1..={CAPTURE_MANY_MAX} entries, got {}",
                self.cameras.len()
            )));
        }
        let mut seen = BTreeSet::new();
        for camera in &self.cameras {
            validate_camera_ref(camera)?;
            if !seen.insert(camera.as_str()) {
                return Err(invalid(format!("camera '{camera}' is listed twice")));
            }
        }
        validate_settle(self.settle_ms)?;
        validate_format(self.format.as_ref())?;
        validate_region(self.region)?;
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        if let Some(c) = &self.controls {
            validate_controls(c)?;
        }
        Ok(())
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(INLINE_WIDTH_DEFAULT)
    }

    pub fn effective_lock_exposure(&self) -> bool {
        self.lock_exposure.unwrap_or(true)
    }

    pub fn effective_save(&self) -> bool {
        self.save.unwrap_or(false)
    }

    pub fn effective_inline(&self) -> bool {
        self.inline.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CaptureManyItem {
    pub camera: String,
    pub ok: bool,
    pub capture: Option<CapturePhotoOutput>,
    pub error: Option<ErrorInfo>,
    /// True when this item's image is attached to the tool result.
    pub inline_included: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CaptureManyOutput {
    pub captures: Vec<CaptureManyItem>,
}

// ---------------------------------------------------------------------------
// capture_sequence
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CaptureSequenceArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Number of frames, 2..=8. The first opens/settles if needed; later frames
    /// reuse the warm session.
    #[schemars(range(min = 2, max = 8))]
    pub frames: u32,
    /// Delay between frames (default 0, max 2000 ms).
    #[serde(default)]
    #[schemars(default = "default_sequence_interval", range(min = 0, max = 2000))]
    pub interval_ms: Option<u64>,
    /// Requested format; omitted fields keep the current/backend choice.
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Controls to apply before the first frame (max 32 entries).
    #[serde(default)]
    pub controls: Option<BTreeMap<String, ControlValue>>,
    /// Persist applied control values to the camera profile (default false).
    #[serde(default)]
    pub persist_controls: bool,
    /// Lock exposure for every frame (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub lock_exposure: Option<bool>,
    /// Convergence for the first cold frame (default 4500 ms).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Inline image width in px (default 1280; never upscales).
    #[serde(default)]
    #[schemars(default = "default_inline_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Save a full-resolution PNG per frame (default false).
    #[serde(default)]
    #[schemars(default = "default_false")]
    pub save: Option<bool>,
    /// Include inline JPEGs (default true). At most four images are attached.
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub inline: Option<bool>,
    /// Crop applied to every frame.
    #[serde(default)]
    pub region: Option<Region>,
}

impl CaptureSequenceArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        if !(2..=CAPTURE_SEQUENCE_MAX).contains(&self.frames) {
            return Err(invalid(format!(
                "frames must be in [2, {CAPTURE_SEQUENCE_MAX}], got {}",
                self.frames
            )));
        }
        if let Some(ms) = self.interval_ms {
            if ms > SEQUENCE_INTERVAL_MAX {
                return Err(invalid(format!(
                    "interval_ms must be <= {SEQUENCE_INTERVAL_MAX}, got {ms}"
                )));
            }
        }
        validate_settle(self.settle_ms)?;
        validate_format(self.format.as_ref())?;
        validate_region(self.region)?;
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        if let Some(c) = &self.controls {
            validate_controls(c)?;
        }
        Ok(())
    }

    pub fn effective_interval_ms(&self) -> u64 {
        self.interval_ms.unwrap_or(0)
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(INLINE_WIDTH_DEFAULT)
    }

    pub fn effective_save(&self) -> bool {
        self.save.unwrap_or(false)
    }

    pub fn effective_inline(&self) -> bool {
        self.inline.unwrap_or(true)
    }

    pub fn effective_lock_exposure(&self) -> bool {
        self.lock_exposure.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SequenceFrame {
    pub index: u32,
    pub capture: CapturePhotoOutput,
    /// True when this frame's image is attached to the tool result.
    pub inline_included: bool,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CaptureSequenceOutput {
    pub camera: String,
    pub frames: Vec<SequenceFrame>,
    pub interval_ms: u64,
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// capture_video / video frames
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CaptureVideoArgs {
    /// Camera reference: registry name, unique id, human-name substring, label, or index.
    pub camera: String,
    /// Clip length in milliseconds (default 3000, 500..=30000).
    #[serde(default)]
    #[schemars(default = "default_video_duration", range(min = 500, max = 30000))]
    pub duration_ms: Option<u64>,
    /// Requested video format; omitted fields keep the current/backend choice.
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Convergence before recording starts (default 4500 ms).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Lock exposure before recording (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub lock_exposure: Option<bool>,
    /// Extract inline keyframes after recording (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub include_frames: Option<bool>,
    /// Keyframes to extract, 1..=4 (default 3).
    #[serde(default)]
    #[schemars(default = "default_video_frames", range(min = 1, max = 4))]
    pub frame_count: Option<u32>,
    /// Inline keyframe width (default 640; never upscales).
    #[serde(default)]
    #[schemars(default = "default_video_frame_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
}

impl CaptureVideoArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        validate_format(self.format.as_ref())?;
        validate_settle(self.settle_ms)?;
        if let Some(ms) = self.duration_ms {
            if !(VIDEO_DURATION_MIN..=VIDEO_DURATION_MAX).contains(&ms) {
                return Err(invalid(format!(
                    "duration_ms must be in [{VIDEO_DURATION_MIN}, {VIDEO_DURATION_MAX}], got {ms}"
                )));
            }
        }
        if let Some(count) = self.frame_count {
            if !(1..=VIDEO_FRAMES_MAX).contains(&count) {
                return Err(invalid(format!(
                    "frame_count must be in [1, {VIDEO_FRAMES_MAX}], got {count}"
                )));
            }
        }
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        Ok(())
    }

    pub fn effective_duration_ms(&self) -> u64 {
        self.duration_ms.unwrap_or(VIDEO_DURATION_DEFAULT)
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }

    pub fn effective_lock_exposure(&self) -> bool {
        self.lock_exposure.unwrap_or(true)
    }

    pub fn effective_include_frames(&self) -> bool {
        self.include_frames.unwrap_or(true)
    }

    pub fn effective_frame_count(&self) -> u32 {
        self.frame_count.unwrap_or(VIDEO_FRAMES_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(VIDEO_FRAME_WIDTH_DEFAULT)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct VideoFrame {
    pub index: u32,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub mean_luma: f64,
    pub sharpness: f64,
    pub inline_width: u32,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CaptureVideoOutput {
    pub camera: String,
    pub file_path: String,
    pub bytes: u64,
    pub duration_ms: u64,
    pub requested_duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub warm: bool,
    pub exposure_lock_requested: bool,
    pub exposure_locked: bool,
    pub exposure_lock_reason: Option<String>,
    pub frames: Vec<VideoFrame>,
    /// Why keyframe extraction failed, when it did; the MP4 is still valid.
    pub frames_error: Option<String>,
    pub timestamp: String,
    pub source: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ExtractFramesArgs {
    /// Saved MP4 file name from list_captures.
    pub name: String,
    /// Explicit timestamps in ms (max 4). Omit for evenly spaced frames.
    #[serde(default)]
    pub times_ms: Option<Vec<u64>>,
    /// Evenly spaced frames when times_ms is omitted (default 3, max 4).
    #[serde(default)]
    #[schemars(default = "default_video_frames", range(min = 1, max = 4))]
    pub count: Option<u32>,
    /// Inline width (default 640; never upscales).
    #[serde(default)]
    #[schemars(default = "default_video_frame_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Include the JPEGs in the response (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub inline: Option<bool>,
}

impl ExtractFramesArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        if self.name.is_empty() || self.name.len() > 256 {
            return Err(invalid("name must be 1..=256 bytes".into()));
        }
        if !self.name.ends_with(".mp4") {
            return Err(invalid("name must be a saved .mp4".into()));
        }
        if self.name.contains('/') || self.name.contains('\\') || self.name.contains("..") {
            return Err(invalid("name must be a file name, not a path".into()));
        }
        if let Some(times) = &self.times_ms {
            if times.is_empty() || times.len() > VIDEO_FRAMES_MAX as usize {
                return Err(invalid(format!(
                    "times_ms must contain 1..={VIDEO_FRAMES_MAX} entries"
                )));
            }
        }
        if let Some(count) = self.count {
            if !(1..=VIDEO_FRAMES_MAX).contains(&count) {
                return Err(invalid(format!(
                    "count must be in [1, {VIDEO_FRAMES_MAX}], got {count}"
                )));
            }
        }
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        Ok(())
    }

    pub fn effective_count(&self) -> u32 {
        self.count.unwrap_or(VIDEO_FRAMES_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(VIDEO_FRAME_WIDTH_DEFAULT)
    }

    pub fn effective_inline(&self) -> bool {
        self.inline.unwrap_or(true)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExtractedFrameOutput {
    pub index: u32,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub mean_luma: f64,
    pub sharpness: f64,
    pub inline_width: u32,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ExtractFramesOutput {
    pub name: String,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub frames: Vec<ExtractedFrameOutput>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct VideoInfoArgs {
    /// Saved MP4 file name from list_captures.
    pub name: String,
}

impl VideoInfoArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        if self.name.is_empty() || self.name.len() > 256 {
            return Err(invalid("name must be 1..=256 bytes".into()));
        }
        if !self.name.ends_with(".mp4") {
            return Err(invalid("name must be a saved .mp4".into()));
        }
        if self.name.contains('/') || self.name.contains('\\') || self.name.contains("..") {
            return Err(invalid("name must be a file name, not a path".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct VideoInfoOutput {
    pub name: String,
    pub bytes: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

// ---------------------------------------------------------------------------
// wait_for_change
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct WaitForChangeArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Crop used for the change score and the returned images.
    #[serde(default)]
    pub region: Option<Region>,
    /// Maximum wait (default 10000 ms).
    #[serde(default)]
    #[schemars(default = "default_wait_timeout", range(min = 100, max = 60000))]
    pub timeout_ms: Option<u64>,
    /// Poll interval (default 500 ms).
    #[serde(default)]
    #[schemars(default = "default_wait_interval", range(min = 100, max = 5000))]
    pub interval_ms: Option<u64>,
    /// Mean absolute luma difference (0..1) that counts as a change (default 0.02).
    #[serde(default)]
    #[schemars(default = "default_wait_threshold")]
    pub threshold: Option<f64>,
    /// Inline image width for the before/after frames (default 640).
    #[serde(default)]
    #[schemars(default = "default_wait_inline_width", range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Include before/after images (default true).
    #[serde(default)]
    #[schemars(default = "default_true")]
    pub inline: Option<bool>,
    /// Convergence for the first cold capture (default 4500 ms).
    #[serde(default)]
    #[schemars(default = "default_settle_ms", range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Lock exposure during the wait (default false; a locked exposure makes
    /// lighting changes visible instead of being auto-corrected).
    #[serde(default)]
    #[schemars(default = "default_false")]
    pub lock_exposure: Option<bool>,
}

impl WaitForChangeArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        validate_region(self.region)?;
        validate_settle(self.settle_ms)?;
        if let Some(ms) = self.timeout_ms {
            if !(100..=WAIT_TIMEOUT_MAX).contains(&ms) {
                return Err(invalid(format!(
                    "timeout_ms must be in [100, {WAIT_TIMEOUT_MAX}], got {ms}"
                )));
            }
        }
        if let Some(ms) = self.interval_ms {
            if !(WAIT_INTERVAL_MIN..=5000).contains(&ms) {
                return Err(invalid(format!(
                    "interval_ms must be in [{WAIT_INTERVAL_MIN}, 5000], got {ms}"
                )));
            }
        }
        if let Some(t) = self.threshold {
            if !t.is_finite() || !(0.001..=0.5).contains(&t) {
                return Err(invalid(format!(
                    "threshold must be a finite number in [0.001, 0.5], got {t}"
                )));
            }
        }
        if let Some(w) = self.max_inline_width {
            if !(INLINE_WIDTH_MIN..=INLINE_WIDTH_MAX).contains(&w) {
                return Err(invalid(format!(
                    "max_inline_width must be in [{INLINE_WIDTH_MIN}, {INLINE_WIDTH_MAX}], got {w}"
                )));
            }
        }
        Ok(())
    }

    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.unwrap_or(WAIT_TIMEOUT_DEFAULT)
    }

    pub fn effective_interval_ms(&self) -> u64 {
        self.interval_ms.unwrap_or(WAIT_INTERVAL_DEFAULT)
    }

    pub fn effective_threshold(&self) -> f64 {
        self.threshold.unwrap_or(WAIT_THRESHOLD_DEFAULT)
    }

    pub fn effective_max_inline_width(&self) -> u32 {
        self.max_inline_width.unwrap_or(640)
    }

    pub fn effective_inline(&self) -> bool {
        self.inline.unwrap_or(true)
    }

    pub fn effective_settle_ms(&self) -> u64 {
        self.settle_ms.unwrap_or(SETTLE_MS_DEFAULT)
    }

    pub fn effective_lock_exposure(&self) -> bool {
        self.lock_exposure.unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WaitForChangeOutput {
    pub camera: String,
    pub changed: bool,
    /// Mean absolute luma difference (0..1) of the last comparison.
    pub score: f64,
    pub threshold: f64,
    pub elapsed_ms: u64,
    pub samples: u32,
    pub before: CapturePhotoOutput,
    pub after: CapturePhotoOutput,
}

// ---------------------------------------------------------------------------
// set_camera_label
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SetCameraLabelArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Semantic label, e.g. "door". Empty clears it.
    #[serde(default)]
    pub label: Option<String>,
}

impl SetCameraLabelArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        if let Some(label) = &self.label {
            validate_label(label)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SetCameraLabelOutput {
    pub name: String,
    pub label: Option<String>,
}

// ---------------------------------------------------------------------------
// list_captures / delete_capture
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct ListCapturesArgs {
    /// Maximum files to return (default 50, max 500).
    #[serde(default)]
    #[schemars(default = "default_captures_limit", range(min = 1, max = 500))]
    pub limit: Option<u32>,
}

impl ListCapturesArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        if let Some(limit) = self.limit {
            if !(1..=CAPTURES_LIST_MAX).contains(&limit) {
                return Err(invalid(format!(
                    "limit must be in [1, {CAPTURES_LIST_MAX}], got {limit}"
                )));
            }
        }
        Ok(())
    }

    pub fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(CAPTURES_LIST_DEFAULT) as usize
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ListCapturesOutput {
    pub captures: Vec<CaptureFile>,
    pub total: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct DeleteCaptureArgs {
    /// File name returned by list_captures (no path separators).
    pub name: String,
}

impl DeleteCaptureArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        if self.name.is_empty() || self.name.len() > 256 {
            return Err(invalid("capture name must be 1..=256 bytes".into()));
        }
        if self.name.contains('/') || self.name.contains('\\') || self.name.contains("..") {
            return Err(invalid(
                "capture name must be a file name, not a path".into(),
            ));
        }
        if !self.name.ends_with(".png") && !self.name.ends_with(".mp4") {
            return Err(invalid("capture name must end with .png or .mp4".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DeleteCaptureOutput {
    pub name: String,
    pub deleted: bool,
}

// ---------------------------------------------------------------------------
// get_camera_settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct GetCameraSettingsArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
}

impl GetCameraSettingsArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UnsupportedControl {
    pub requested_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GetCameraSettingsOutput {
    pub name: String,
    pub status: CameraStatus,
    pub active_format: ActiveFormat,
    pub controls: Vec<ControlDescriptor>,
    /// Persisted controls the camera no longer exposes (honest, plan §6).
    pub unsupported: Vec<UnsupportedControl>,
    /// Controls pinned in the persisted profile.
    pub profile_persisted: BTreeMap<String, ControlValue>,
}

// ---------------------------------------------------------------------------
// set_camera_settings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SetCameraSettingsArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
    /// Controls to apply (max 32 entries). Values: bool, integer, float, or string.
    pub controls: BTreeMap<String, ControlValue>,
    /// Persist applied values to the camera profile (default false).
    #[serde(default)]
    pub persist: bool,
}

impl SetCameraSettingsArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)?;
        if self.controls.is_empty() {
            return Err(invalid("controls must not be empty".into()));
        }
        validate_controls(&self.controls)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SetCameraSettingsOutput {
    pub applied: Vec<ControlChange>,
    pub rejected: Vec<ControlRejection>,
}

// ---------------------------------------------------------------------------
// close_camera
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CloseCameraArgs {
    /// Camera reference: registry name, unique id, human-name substring, or index.
    pub camera: String,
}

impl CloseCameraArgs {
    pub fn validate(&self) -> crate::backend::Result<()> {
        validate_camera_ref(&self.camera)
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CloseCameraOutput {
    pub name: String,
    pub closed: bool,
    pub was_warm: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema_value<T: JsonSchema>() -> serde_json::Value {
        serde_json::to_value(schemars::schema_for!(T)).unwrap()
    }

    fn find_number(v: &serde_json::Value, key: &str) -> Vec<f64> {
        let mut out = Vec::new();
        match v {
            serde_json::Value::Object(m) => {
                if let Some(n) = m.get(key).and_then(|x| x.as_f64()) {
                    out.push(n);
                }
                for val in m.values() {
                    out.extend(find_number(val, key));
                }
            }
            serde_json::Value::Array(a) => {
                for val in a {
                    out.extend(find_number(val, key));
                }
            }
            _ => {}
        }
        out
    }

    #[test]
    fn capture_schema_documents_bounds_and_has_no_dir() {
        let s = schema_value::<CapturePhotoArgs>();
        let props = s.get("properties").unwrap();
        assert!(props.get("camera").is_some());
        assert!(props.get("dir").is_none(), "dir? must not exist (plan §6)");
        assert!(find_number(&s, "maximum").contains(&30000.0));
        assert!(find_number(&s, "maximum").contains(&3840.0));
        assert!(find_number(&s, "minimum").contains(&64.0));
        assert_eq!(props["settle_ms"]["default"], serde_json::json!(4500));
        assert_eq!(props["lock_exposure"]["default"], serde_json::json!(true));
        assert_eq!(props["save"]["default"], serde_json::json!(true));
    }

    #[test]
    fn capture_defaults_and_validation() {
        let base: CapturePhotoArgs =
            serde_json::from_value(serde_json::json!({"camera": "s600"})).unwrap();
        assert!(base.validate().is_ok());
        assert_eq!(base.effective_settle_ms(), SETTLE_MS_DEFAULT);
        assert_eq!(base.effective_max_inline_width(), INLINE_WIDTH_DEFAULT);
        assert!(base.effective_lock_exposure());
        assert!(base.effective_save());
        assert!(base.effective_inline());

        let mut bad = base.clone();
        bad.settle_ms = Some(SETTLE_MS_MAX + 1);
        assert!(matches!(
            bad.validate(),
            Err(crate::backend::Error::InvalidParam(_))
        ));

        let mut bad = base.clone();
        bad.max_inline_width = Some(INLINE_WIDTH_MIN - 1);
        assert!(bad.validate().is_err());

        let mut bad = base;
        bad.controls = Some(
            (0..(CONTROLS_MAX as i64 + 1))
                .map(|i| (format!("c{i}"), ControlValue::Int(i)))
                .collect(),
        );
        assert!(bad.validate().is_err());
    }

    #[test]
    fn bounds_reject_oversized_inputs() {
        let long_camera = "x".repeat(CAMERA_REF_MAX + 1);
        let bad: CapturePhotoArgs =
            serde_json::from_value(serde_json::json!({"camera": long_camera})).unwrap();
        assert!(bad.validate().is_err(), "camera ref over the cap");

        let mut args: CapturePhotoArgs =
            serde_json::from_value(serde_json::json!({"camera": "s600"})).unwrap();
        args.format = Some(FormatRequest {
            width: Some(8_193),
            height: Some(8_193),
            fps: None,
            fourcc: None,
        });
        assert!(args.validate().is_err(), "8193x8193 exceeds the pixel cap");

        args.format = Some(FormatRequest {
            width: Some(8_192),
            height: Some(8_192),
            fps: None,
            fourcc: None,
        });
        assert!(args.validate().is_ok(), "8192x8192 is the documented cap");

        args.format = Some(FormatRequest {
            width: Some(640),
            height: Some(480),
            fps: None,
            fourcc: Some("TOOLONGFOURCC".into()),
        });
        assert!(args.validate().is_err(), "fourcc over 8 bytes");

        args.format = None;
        let mut controls = BTreeMap::new();
        controls.insert("x".repeat(CONTROL_ID_MAX + 1), ControlValue::Int(1));
        args.controls = Some(controls);
        assert!(args.validate().is_err(), "control id over the cap");

        let mut controls = BTreeMap::new();
        controls.insert(
            "label".into(),
            ControlValue::Str("x".repeat(CONTROL_STRING_MAX + 1)),
        );
        args.controls = Some(controls);
        assert!(args.validate().is_err(), "string value over the cap");
    }

    #[test]
    fn set_settings_validation() {
        let empty: SetCameraSettingsArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "controls": {}
        }))
        .unwrap();
        assert!(empty.validate().is_err());

        let ok: SetCameraSettingsArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "controls": {"brightness": 70}
        }))
        .unwrap();
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn batch_wait_and_capture_history_validation() {
        let batch: CaptureManyArgs = serde_json::from_value(serde_json::json!({
            "cameras": ["s600", "s600-2"], "save": false, "inline": true
        }))
        .unwrap();
        assert!(batch.validate().is_ok());
        assert!(!batch.effective_save());
        assert_eq!(batch.effective_settle_ms(), SETTLE_MS_DEFAULT);

        let dup: CaptureManyArgs = serde_json::from_value(serde_json::json!({
            "cameras": ["s600", "s600"]
        }))
        .unwrap();
        assert!(dup.validate().is_err());

        let seq: CaptureSequenceArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "frames": 3
        }))
        .unwrap();
        assert!(seq.validate().is_ok());
        assert_eq!(seq.effective_interval_ms(), 0);

        let bad_seq: CaptureSequenceArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "frames": 1
        }))
        .unwrap();
        assert!(bad_seq.validate().is_err());

        let wait: WaitForChangeArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600"
        }))
        .unwrap();
        assert!(wait.validate().is_ok());
        assert_eq!(wait.effective_timeout_ms(), WAIT_TIMEOUT_DEFAULT);
        assert_eq!(wait.effective_threshold(), WAIT_THRESHOLD_DEFAULT);

        let bad_wait: WaitForChangeArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "threshold": 2.0
        }))
        .unwrap();
        assert!(bad_wait.validate().is_err());

        let bad_delete: DeleteCaptureArgs = serde_json::from_value(serde_json::json!({
            "name": "../evil.png"
        }))
        .unwrap();
        assert!(bad_delete.validate().is_err());

        let bad_label: SetCameraLabelArgs = serde_json::from_value(serde_json::json!({
            "camera": "s600", "label": "door\n"
        }))
        .unwrap();
        assert!(bad_label.validate().is_err());
    }

    #[test]
    fn outputs_serialize_with_expected_keys() {
        let out = CapturePhotoOutput {
            camera: "s600".into(),
            file_path: Some("/tmp/x.png".into()),
            saved: true,
            actual_width: 1920,
            actual_height: 1080,
            output_width: 1920,
            output_height: 1080,
            region: None,
            fourcc: "MJPG".into(),
            fps: 30.0,
            fps_estimated: false,
            settle_ms_used: 4500,
            frame_age_ms: Some(42),
            mean_luma: 128.0,
            sharpness: 12.5,
            warm: false,
            exposure_lock_requested: true,
            exposure_locked: true,
            exposure_lock_reason: None,
            controls_applied: vec!["brightness".into()],
            controls_rejected: vec![RejectedControl {
                id: "zoom_digital".into(),
                code: "not_supported_by_camera".into(),
            }],
            apply_errors: Vec::new(),
            inline_width: 1280,
            timestamp: "2026-12-09T16:00:00Z".into(),
            source: "nokhwa-avf".into(),
        };
        let v = serde_json::to_value(&out).unwrap();
        for key in [
            "camera",
            "file_path",
            "settle_ms_used",
            "exposure_locked",
            "controls_rejected",
            "inline_width",
            "timestamp",
            "source",
        ] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
        // The output schema is derivable (used for outputSchema on the tool).
        let s = schema_value::<CapturePhotoOutput>();
        assert!(s.get("properties").unwrap().get("file_path").is_some());
    }
}
