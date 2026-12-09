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
use crate::registry::{CameraStatus, ControlChange, ControlRejection};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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

fn invalid(msg: String) -> crate::backend::Error {
    crate::backend::Error::InvalidParam(msg)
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
    /// Supported formats sorted by pixel count descending (cap 8).
    pub formats_top: Vec<FormatDescriptor>,
    /// Control ids the camera exposes — honest capability reporting (plan §6).
    pub controls_supported: Vec<String>,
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
    #[schemars(range(min = 0, max = 30000))]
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
    pub lock_exposure: Option<bool>,
    /// Convergence after open/format change (default 4500 ms; warm captures skip it).
    #[serde(default)]
    #[schemars(range(min = 0, max = 30000))]
    pub settle_ms: Option<u64>,
    /// Inline image width in px (default 1280; never upscales).
    #[serde(default)]
    #[schemars(range(min = 64, max = 3840))]
    pub max_inline_width: Option<u32>,
    /// Save the full-resolution PNG under <config>/captures (default true).
    #[serde(default)]
    pub save: Option<bool>,
    /// Include the inline JPEG in the response (default true). False returns
    /// metadata only; `save:false` separately stops the disk write.
    #[serde(default)]
    pub inline: Option<bool>,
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
    pub fourcc: String,
    pub fps: f64,
    /// True when `fps` is the advertised/format rate, not a verified duration.
    pub fps_estimated: bool,
    /// Convergence time actually spent (small on warm captures).
    pub settle_ms_used: u64,
    /// Age of the delivered frame from its device PTS, when available.
    pub frame_age_ms: Option<u64>,
    /// True when an open session with an unchanged format was reused.
    pub warm: bool,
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
    fn outputs_serialize_with_expected_keys() {
        let out = CapturePhotoOutput {
            camera: "s600".into(),
            file_path: Some("/tmp/x.png".into()),
            saved: true,
            actual_width: 1920,
            actual_height: 1080,
            fourcc: "MJPG".into(),
            fps: 30.0,
            fps_estimated: false,
            settle_ms_used: 4500,
            frame_age_ms: Some(42),
            warm: false,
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
