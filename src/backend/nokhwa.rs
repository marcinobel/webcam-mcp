//! nokhwa backend (plan §4/§5) — macOS AVFoundation via `nokhwa` 0.10.11.
//!
//! Verified against the vendored sources (2026-12-09):
//! - `nokhwa::query(ApiBackend::Auto)` enumerates devices; on AVFoundation the
//!   device's **uniqueID is `CameraInfo::misc()`** (nokhwa-bindings-macos-0.2.4
//!   src/lib.rs:594) — this is the stable identity anchor (§5).
//! - `Camera` is `Send` only behind `camera-sync-impl` (nokhwa src/camera.rs:581)
//!   — enabled in Cargo.toml, asserted below.
//! - On macOS, `KnownCameraControl::{Focus,Exposure,WhiteBalance}` are **enum**
//!   controls (0=locked, 1=auto, 2=continuous, …) — mapped to the tool-facing
//!   `*_auto` booleans the pipeline expects (plan §6).
//! - 420v/420f bi-planar buffers are **labelled `FrameFormat::YUYV`** by the
//!   bindings (nokhwa-bindings-macos src/lib.rs:397-403); the converter tells
//!   YUY2 from NV12 by buffer size.
//! - TCC: `nokhwa_initialize(callback)` wraps `requestAccessForMediaType`;
//!   `nokhwa_check()` reflects the authorization status.

use super::{
    ActiveFormat, CameraBackend, CameraDescriptor, CameraSession, Capabilities, ControlDescriptor,
    ControlValue, Error, FormatDescriptor, FormatRequest, Frame, Range, Result, ValueType,
};
use nokhwa::utils::{
    ApiBackend, CameraControl, CameraFormat, CameraIndex, ControlValueDescription, FrameFormat,
    KnownCameraControl, KnownCameraControlFlag, RequestedFormat, RequestedFormatType,
};
use nokhwa::{nokhwa_check, nokhwa_initialize, query, Camera, NokhwaError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Preferred pixel formats for requests (order matters: cheapest decode first).
const WANTED_FORMATS: &[FrameFormat] = &[
    FrameFormat::MJPEG,
    FrameFormat::YUYV,
    FrameFormat::NV12,
    FrameFormat::GRAY,
    FrameFormat::RAWRGB,
    FrameFormat::RAWBGR,
];

const DEFAULT_WIDTH: u32 = 1920;
const DEFAULT_HEIGHT: u32 = 1080;
const DEFAULT_FPS: u32 = 30;
/// Capability probes are expensive; a cached answer older than this is
/// refreshed (plan §6).
const CAPS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

pub struct NokhwaBackend {
    /// Capabilities cache keyed by unique id (or human name when absent), so
    /// `list_cameras` never opens a second handle on an already-open camera.
    caps_cache: Mutex<HashMap<String, (Instant, Capabilities)>>,
}

impl NokhwaBackend {
    pub fn new() -> Self {
        Self {
            caps_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Backend id for metadata, e.g. `nokhwa-avf`.
    pub fn platform_id() -> &'static str {
        if cfg!(target_os = "macos") {
            "nokhwa-avf"
        } else if cfg!(target_os = "linux") {
            "nokhwa-v4l2"
        } else if cfg!(target_os = "windows") {
            "nokhwa-msmf"
        } else {
            "nokhwa"
        }
    }

    fn cache_key(d: &CameraDescriptor) -> String {
        d.unique_string
            .clone()
            .unwrap_or_else(|| format!("{}#{}", d.human_name, d.index))
    }
}

impl Default for NokhwaBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// Ensure AVFoundation permission is settled exactly once.
///
/// `nokhwa_check()` is a cheap status read; when not authorized we request
/// access and wait for the callback. A headless launch with no prompt surface
/// times out → `tcc_denied` (plan §8).
fn ensure_initialized() -> Result<()> {
    // Cache success only: a denial or timeout must be retryable without a
    // process restart (plan §2.1/§2.2). The lock prevents duplicate prompts.
    static AUTHORIZED: AtomicBool = AtomicBool::new(false);
    static INIT_LOCK: Mutex<()> = Mutex::new(());

    if AUTHORIZED.load(Ordering::Acquire) {
        return Ok(());
    }
    if nokhwa_check() {
        AUTHORIZED.store(true, Ordering::Release);
        return Ok(());
    }

    let _guard = INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if AUTHORIZED.load(Ordering::Acquire) {
        return Ok(());
    }
    if nokhwa_check() {
        AUTHORIZED.store(true, Ordering::Release);
        return Ok(());
    }

    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    let tx = Mutex::new(tx);
    nokhwa_initialize(move |granted| {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(granted);
        }
    });
    match rx.recv_timeout(std::time::Duration::from_secs(120)) {
        Ok(true) => {
            AUTHORIZED.store(true, Ordering::Release);
            Ok(())
        }
        Ok(false) => {
            tracing::warn!("camera permission denied");
            Err(Error::TccDenied)
        }
        Err(_) => {
            tracing::warn!("camera permission request timed out; retryable");
            Err(Error::TccPending)
        }
    }
}

fn map_err(e: NokhwaError) -> Error {
    let full = e.to_string();
    let lower = full.to_lowercase();
    if ["authoriz", "permission", "denied", "tcc", "not allowed"]
        .iter()
        .any(|p| lower.contains(p))
    {
        return Error::TccDenied;
    }
    if [
        "busy",
        "in use",
        "already in",
        "lock rejected",
        "lockforconfiguration",
        "cannot lock for configuration",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return Error::DeviceBusy(full);
    }
    match e {
        NokhwaError::SetPropertyError {
            property,
            value,
            error,
        } => {
            let el = error.to_lowercase();
            if el.contains("read only")
                || el.contains("disabled")
                || el.contains("not supported")
                || el.contains("unsupported")
                || el.contains("does not exist")
            {
                Error::NotSupportedByCamera {
                    control: property,
                    reason: error,
                }
            } else if el.contains("verify") || el.contains("range") {
                Error::OutOfRange {
                    control: property,
                    value,
                    range: "advertised range".into(),
                }
            } else {
                Error::Backend(format!("set {property}={value}: {error}"))
            }
        }
        NokhwaError::UnsupportedOperationError(_) | NokhwaError::NotImplementedError(_) => {
            Error::NotExposedByBackend { feature: full }
        }
        NokhwaError::ReadFrameError(msg) => {
            let ml = msg.to_lowercase();
            if ml.contains("disconnect") || ml.contains("closed") {
                Error::DeviceOffline(full)
            } else {
                Error::GrabTimeout
            }
        }
        NokhwaError::GetPropertyError { property, .. } if property == "activeFormat" => {
            Error::DeviceOffline(full)
        }
        NokhwaError::OpenDeviceError(_, _) => Error::DeviceOffline(full),
        // The device exists but the stream could not start (another app grabbed
        // it, or the session was interrupted): transient, not offline.
        NokhwaError::OpenStreamError(_) => Error::DeviceBusy(full),
        _ => Error::Backend(full),
    }
}

fn active_from(cf: CameraFormat) -> ActiveFormat {
    ActiveFormat {
        width: cf.width(),
        height: cf.height(),
        fps: f64::from(cf.frame_rate()),
        fps_estimated: true,
        fourcc: cf.format().to_string(),
    }
}

fn parse_fourcc(s: &str) -> Result<FrameFormat> {
    match s.trim().to_ascii_uppercase().as_str() {
        "MJPEG" | "MJPG" => Ok(FrameFormat::MJPEG),
        "YUYV" | "YUY2" => Ok(FrameFormat::YUYV),
        "NV12" => Ok(FrameFormat::NV12),
        "GRAY" | "GREY" => Ok(FrameFormat::GRAY),
        "RAWRGB" => Ok(FrameFormat::RAWRGB),
        "RAWBGR" => Ok(FrameFormat::RAWBGR),
        other => Err(Error::InvalidParam(format!(
            "unknown fourcc '{other}'; expected one of MJPEG/MJPG, YUYV/YUY2, NV12, GRAY, RAWRGB, RAWBGR"
        ))),
    }
}

/// Tool-facing id for a nokhwa control (plan §6 naming conventions).
///
/// On macOS the bindings' enum names are misleading: `Brightness` is actually
/// ISO, `Gamma` is exposure duration, and `Iris` is the (read-only) lens
/// aperture. The ids below follow what the camera really exposes.
fn control_id(k: KnownCameraControl) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        match k {
            KnownCameraControl::Brightness => return Some("iso"),
            // Exposure duration is reported in raw CMTime value units without
            // its timescale — not usable, so do not advertise it.
            KnownCameraControl::Gamma => return None,
            KnownCameraControl::Iris => return Some("lens_aperture"),
            KnownCameraControl::BacklightComp => return Some("low_light_comp"),
            KnownCameraControl::Other(0) | KnownCameraControl::Other(2) => return None, // POI (Point)
            KnownCameraControl::Other(1) => return Some("focus_manual"),
            KnownCameraControl::Other(3) => return Some("exposure_face_driven"),
            KnownCameraControl::Other(4) => return Some("exposure_target_bias"),
            KnownCameraControl::Other(5) => return Some("torch"),
            KnownCameraControl::Other(6) => return Some("distortion_correction"),
            _ => {}
        }
    }
    Some(match k {
        KnownCameraControl::Brightness => "brightness",
        KnownCameraControl::Contrast => "contrast",
        KnownCameraControl::Hue => "hue",
        KnownCameraControl::Saturation => "saturation",
        KnownCameraControl::Sharpness => "sharpness",
        KnownCameraControl::Gamma => "gamma",
        KnownCameraControl::WhiteBalance => "whitebalance_auto",
        KnownCameraControl::BacklightComp => "backlight_comp",
        KnownCameraControl::Gain => "gain",
        KnownCameraControl::Pan => "pan",
        KnownCameraControl::Tilt => "tilt",
        KnownCameraControl::Zoom => "zoom_digital",
        KnownCameraControl::Exposure => "exposure_auto",
        KnownCameraControl::Iris => "iris",
        KnownCameraControl::Focus => "focus_auto",
        KnownCameraControl::Other(_) => return None,
    })
}

/// Inverse of [`control_id`]. Only the nokhwa control path and tests need it;
/// macOS writes go straight from the tool id to AVFoundation.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn known_from_id(id: &str) -> Option<KnownCameraControl> {
    #[cfg(target_os = "macos")]
    {
        match id {
            "iso" => return Some(KnownCameraControl::Brightness),
            "exposure_duration" => return Some(KnownCameraControl::Gamma),
            "lens_aperture" => return Some(KnownCameraControl::Iris),
            "low_light_comp" => return Some(KnownCameraControl::BacklightComp),
            "focus_manual" => return Some(KnownCameraControl::Other(1)),
            "exposure_face_driven" => return Some(KnownCameraControl::Other(3)),
            "exposure_target_bias" => return Some(KnownCameraControl::Other(4)),
            "torch" => return Some(KnownCameraControl::Other(5)),
            "distortion_correction" => return Some(KnownCameraControl::Other(6)),
            _ => {}
        }
    }
    Some(match id {
        "brightness" => KnownCameraControl::Brightness,
        "contrast" => KnownCameraControl::Contrast,
        "hue" => KnownCameraControl::Hue,
        "saturation" => KnownCameraControl::Saturation,
        "sharpness" => KnownCameraControl::Sharpness,
        "gamma" => KnownCameraControl::Gamma,
        "whitebalance_auto" => KnownCameraControl::WhiteBalance,
        "backlight_comp" => KnownCameraControl::BacklightComp,
        "gain" => KnownCameraControl::Gain,
        "pan" => KnownCameraControl::Pan,
        "tilt" => KnownCameraControl::Tilt,
        "zoom_digital" => KnownCameraControl::Zoom,
        "exposure_auto" => KnownCameraControl::Exposure,
        "iris" => KnownCameraControl::Iris,
        "focus_auto" => KnownCameraControl::Focus,
        _ => return None,
    })
}

fn is_mode_control(k: KnownCameraControl) -> bool {
    matches!(
        k,
        KnownCameraControl::Focus | KnownCameraControl::Exposure | KnownCameraControl::WhiteBalance
    )
}

/// Controls this backend can actually write on the current platform. Anything
/// else is readable but must not advertise `manual_supported`.
fn backend_can_write(id: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(
            id,
            "focus_auto"
                | "exposure_auto"
                | "whitebalance_auto"
                | "focus_manual"
                | "zoom_digital"
                | "exposure_target_bias"
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = id;
        true
    }
}

fn finite_float(value: f64) -> Option<ControlValue> {
    value.is_finite().then_some(ControlValue::Float(value))
}

fn float_default(value: f64, min: f64, max: f64) -> Option<ControlValue> {
    (value.is_finite() && value >= min && value <= max).then_some(ControlValue::Float(value))
}

fn control_descriptor(c: &CameraControl) -> Option<ControlDescriptor> {
    let id = control_id(c.control())?.to_string();
    let label = c.name().to_string();
    // Honest capabilities: a read-only/disabled control, or one the macOS write
    // layer does not implement, is readable but not settable.
    let writable = backend_can_write(&id)
        && !c.flag().iter().any(|f| {
            matches!(
                f,
                KnownCameraControlFlag::ReadOnly | KnownCameraControlFlag::Disabled
            )
        });
    match c.description() {
        ControlValueDescription::Enum {
            value,
            possible,
            default,
        } => {
            if is_mode_control(c.control()) {
                // Mode enum → tool-facing boolean. Only auto (1) and
                // continuous (2) mean `true`; locked (0) and custom (3) are
                // `false`. Omit `default`: the current mode is the truth.
                Some(ControlDescriptor {
                    id,
                    label,
                    value_type: ValueType::Bool,
                    range: None,
                    default: None,
                    auto_supported: writable && possible.iter().any(|v| matches!(*v, 1 | 2)),
                    manual_supported: writable && possible.iter().any(|v| matches!(*v, 0 | 3)),
                    current: Some(ControlValue::Bool(matches!(*value, 1 | 2))),
                })
            } else {
                let (min, max) = (
                    possible.iter().min().copied()? as f64,
                    possible.iter().max().copied()? as f64,
                );
                let usable = max > min;
                Some(ControlDescriptor {
                    id,
                    label,
                    value_type: ValueType::Int,
                    range: usable.then_some(Range {
                        min,
                        max,
                        step: Some(1.0),
                    }),
                    default: Some(ControlValue::Int(*default)),
                    auto_supported: false,
                    manual_supported: writable && usable,
                    current: Some(ControlValue::Int(*value)),
                })
            }
        }
        ControlValueDescription::IntegerRange {
            min,
            max,
            value,
            step,
            default,
        } => {
            let (min_f, max_f) = (*min as f64, *max as f64);
            let usable = max_f > min_f;
            Some(ControlDescriptor {
                id,
                label,
                value_type: ValueType::Int,
                range: usable.then_some(Range {
                    min: min_f,
                    max: max_f,
                    step: (*step > 0).then_some(*step as f64),
                }),
                default: (*default >= *min && *default <= *max)
                    .then_some(ControlValue::Int(*default)),
                auto_supported: false,
                manual_supported: writable && usable,
                current: Some(ControlValue::Int(*value)),
            })
        }
        ControlValueDescription::Integer {
            value,
            default,
            step,
        } => {
            let _ = step;
            Some(ControlDescriptor {
                id,
                label,
                value_type: ValueType::Int,
                range: None,
                default: Some(ControlValue::Int(*default)),
                auto_supported: false,
                manual_supported: writable,
                current: Some(ControlValue::Int(*value)),
            })
        }
        ControlValueDescription::FloatRange {
            min,
            max,
            value,
            step,
            default,
        } => {
            let usable = *max > *min;
            Some(ControlDescriptor {
                id,
                label,
                value_type: ValueType::Float,
                range: usable.then_some(Range {
                    min: *min,
                    max: *max,
                    step: (*step > f64::MIN_POSITIVE).then_some(*step),
                }),
                default: float_default(*default, *min, *max),
                auto_supported: false,
                manual_supported: writable && usable,
                current: Some(ControlValue::Float(*value)),
            })
        }
        ControlValueDescription::Float {
            value,
            default,
            step,
        } => {
            let _ = step;
            Some(ControlDescriptor {
                id,
                label,
                value_type: ValueType::Float,
                range: None,
                default: finite_float(*default),
                auto_supported: false,
                manual_supported: writable,
                current: Some(ControlValue::Float(*value)),
            })
        }
        ControlValueDescription::Boolean { value, default } => Some(ControlDescriptor {
            id,
            label,
            value_type: ValueType::Bool,
            range: None,
            default: Some(ControlValue::Bool(*default)),
            auto_supported: false,
            manual_supported: writable,
            current: Some(ControlValue::Bool(*value)),
        }),
        // String/Bytes/KeyValuePair/Point/RGB are not representable in the P1
        // ControlValue vocabulary — honest absence, never emulation (plan §6).
        _ => None,
    }
}

impl CameraBackend for NokhwaBackend {
    fn id(&self) -> &'static str {
        Self::platform_id()
    }

    fn list(&self) -> Result<Vec<CameraDescriptor>> {
        ensure_initialized()?;
        let infos = query(ApiBackend::Auto).map_err(map_err)?;
        Ok(infos
            .iter()
            .enumerate()
            .map(|(i, info)| {
                let misc = info.misc();
                CameraDescriptor {
                    backend: self.id().to_string(),
                    index: i as u32,
                    unique_string: if misc.trim().is_empty() {
                        None
                    } else {
                        Some(misc)
                    },
                    human_name: info.human_name(),
                }
            })
            .collect())
    }

    fn capabilities(&self, d: &CameraDescriptor) -> Result<Capabilities> {
        let key = Self::cache_key(d);
        if let Ok(cache) = self.caps_cache.lock() {
            if let Some((at, caps)) = cache.get(&key) {
                if at.elapsed() < CAPS_TTL {
                    return Ok(caps.clone());
                }
            }
        }
        ensure_initialized()?;
        let index = device_key(d);
        let formats = device_formats(&index)?;
        // Read controls without constructing a Camera: `Camera::new` applies a
        // format (set_all), which would reconfigure a camera that is currently
        // streaming for another session.
        #[cfg(target_os = "macos")]
        let controls = {
            use nokhwa_bindings_macos::AVCaptureDevice;
            AVCaptureDevice::new(&index)
                .map_err(map_err)?
                .get_controls()
                .map_err(map_err)?
                .iter()
                .filter_map(control_descriptor)
                .collect()
        };
        #[cfg(not(target_os = "macos"))]
        let controls = {
            let camera = build_camera(&index, &formats, None, None)?;
            camera
                .camera_controls()
                .map_err(map_err)?
                .iter()
                .filter_map(control_descriptor)
                .collect()
        };
        let caps = Capabilities {
            formats: formats.iter().map(format_descriptor).collect(),
            controls,
        };
        if let Ok(mut cache) = self.caps_cache.lock() {
            cache.insert(key, (Instant::now(), caps.clone()));
        }
        Ok(caps)
    }

    fn open(
        &self,
        d: &CameraDescriptor,
        fmt: Option<&FormatRequest>,
    ) -> Result<Box<dyn CameraSession + Send>> {
        ensure_initialized()?;
        let index = device_key(d);
        let formats = device_formats(&index)?;
        let mut camera = build_camera(&index, &formats, fmt, None)?;
        camera.open_stream().map_err(map_err)?;
        // Cache capabilities from the live session for later list_cameras calls.
        if let Ok(controls) = camera.camera_controls() {
            let caps = Capabilities {
                formats: formats.iter().map(format_descriptor).collect(),
                controls: controls.iter().filter_map(control_descriptor).collect(),
            };
            if let Ok(mut cache) = self.caps_cache.lock() {
                cache.insert(Self::cache_key(d), (Instant::now(), caps));
            }
        }
        Ok(Box::new(NokhwaSession {
            camera: Some(camera),
            index,
            label: d.human_name.clone(),
            applied: fmt.cloned(),
        }))
    }
}

/// Whether the device still resolves by its stable handle. Used to turn a read
/// timeout on a vanished camera into `device_offline` instead of `grab_timeout`.
#[cfg(target_os = "macos")]
fn device_alive(index: &CameraIndex) -> bool {
    use nokhwa_bindings_macos::AVCaptureDevice;
    AVCaptureDevice::new(index).is_ok()
}

#[cfg(not(target_os = "macos"))]
fn device_alive(_index: &CameraIndex) -> bool {
    true
}

/// Stable device handle for opening: the AVFoundation uniqueID when the
/// backend reports one. Enumeration order (and thus `CameraIndex::Index`)
/// is not stable across calls on macOS, so the index alone can address the
/// wrong camera — the uniqueID cannot.
fn device_key(d: &CameraDescriptor) -> CameraIndex {
    match d.unique_string.as_deref() {
        Some(s) if !s.trim().is_empty() => CameraIndex::String(s.to_string()),
        _ => CameraIndex::Index(d.index),
    }
}

/// Construct a `Camera` with the exact chosen format.
fn new_camera(index: &CameraIndex, format: CameraFormat) -> Result<Camera> {
    let camera = Camera::new(
        index.clone(),
        RequestedFormat::with_formats(RequestedFormatType::Exact(format), WANTED_FORMATS),
    )
    .map_err(map_err)?;
    Ok(camera)
}

/// Choose a format and build the camera; if `set_all` rejects the frame rate
/// (it only matches a range's *max* fps, so listed minima are not settable),
/// retry once with the highest fps for the same resolution + fourcc.
fn build_camera(
    index: &CameraIndex,
    formats: &[CameraFormat],
    req: Option<&FormatRequest>,
    current: Option<CameraFormat>,
) -> Result<Camera> {
    let chosen = choose_format(formats, req, current)?;
    match new_camera(index, chosen) {
        Ok(camera) => Ok(camera),
        Err(e) => {
            // A maximum-rate fallback is only honest when the caller did not
            // ask for a specific fps. An explicit rate that the device rejects
            // must surface as not_supported_by_camera, not be silently raised.
            if req.and_then(|r| r.fps).is_some() {
                return Err(e);
            }
            match max_fps_variant(formats, chosen) {
                Some(alt) => {
                    tracing::debug!(
                        requested = %chosen,
                        fallback = %alt,
                        error = %e,
                        "frame rate not settable, retrying with the range maximum"
                    );
                    new_camera(index, alt)
                }
                None => Err(e),
            }
        }
    }
}

fn max_fps_variant(formats: &[CameraFormat], chosen: CameraFormat) -> Option<CameraFormat> {
    formats
        .iter()
        .filter(|f| {
            f.width() == chosen.width()
                && f.height() == chosen.height()
                && f.format() == chosen.format()
        })
        .max_by_key(|f| f.frame_rate())
        .copied()
        .filter(|f| *f != chosen)
}

/// Real format list for a device.
///
/// nokhwa 0.10.11's AVFoundation adapter inverts the fourcc filter in
/// `compatible_list_by_resolution` (upstream bug), so its
/// `compatible_camera_formats()` is unusable — read the device's formats from
/// the bindings directly instead.
#[cfg(target_os = "macos")]
fn device_formats(index: &CameraIndex) -> Result<Vec<CameraFormat>> {
    use nokhwa_bindings_macos::AVCaptureDevice;
    let dev = AVCaptureDevice::new(index).map_err(map_err)?;
    let mut formats = dev.supported_formats().map_err(map_err)?;
    formats.sort_by_key(|f| (f.width(), f.height(), f.frame_rate(), f.format()));
    formats.dedup_by(|a, b| {
        a.width() == b.width()
            && a.height() == b.height()
            && a.frame_rate() == b.frame_rate()
            && a.format() == b.format()
    });
    Ok(formats)
}

#[cfg(not(target_os = "macos"))]
fn device_formats(index: &CameraIndex) -> Result<Vec<CameraFormat>> {
    let mut cam = Camera::new(
        index.clone(),
        RequestedFormat::new::<nokhwa::pixel_format::RgbFormat>(
            RequestedFormatType::AbsoluteHighestResolution,
        ),
    )
    .map_err(map_err)?;
    cam.compatible_camera_formats().map_err(map_err)
}

/// Maximum allowed aspect-ratio difference (width/height) for a request to be
/// considered satisfiable. 16:10 vs 16:9 is 0.044 and may match; 4:3 vs 16:9
/// is 0.444 and must not silently replace a widescreen request.
const ASPECT_TOLERANCE: f64 = 0.1;

/// Pick the closest real device format for a request (own selector — the
/// upstream `Closest` fulfillment is broken for the same AVFoundation reasons).
///
/// Aspect ratio is the primary score, area the tie-breaker: prefer the
/// smallest format at least as large as the request, else the largest below.
/// A partial request fills the missing dimension from the base aspect so a
/// width-only request does not accidentally demand a square frame.
fn choose_format(
    formats: &[CameraFormat],
    req: Option<&FormatRequest>,
    current: Option<CameraFormat>,
) -> Result<CameraFormat> {
    let base = current.unwrap_or_else(|| {
        CameraFormat::new_from(
            DEFAULT_WIDTH,
            DEFAULT_HEIGHT,
            FrameFormat::YUYV,
            DEFAULT_FPS,
        )
    });
    let base_aspect = f64::from(base.width()) / f64::from(base.height());
    let (want_w, want_h) = match (req.and_then(|r| r.width), req.and_then(|r| r.height)) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ((f64::from(w) / base_aspect).round().max(1.0)) as u32),
        (None, Some(h)) => (((f64::from(h) * base_aspect).round().max(1.0)) as u32, h),
        (None, None) => (base.width(), base.height()),
    };
    if want_w == 0 || want_h == 0 {
        return Err(Error::InvalidParam(
            "format width and height must be positive".into(),
        ));
    }
    let want_fps = req.and_then(|r| r.fps).map(|f| f.round().max(1.0) as u32);
    let want_fmt = match req.and_then(|r| r.fourcc.as_deref()) {
        Some(s) => Some(parse_fourcc(s)?),
        None => None,
    };

    let candidates: Vec<&CameraFormat> = formats
        .iter()
        .filter(|f| want_fmt.is_none_or(|w| f.format() == w))
        .filter(|f| f.width() > 0 && f.height() > 0)
        .collect();
    if candidates.is_empty() {
        let available: std::collections::BTreeSet<String> =
            formats.iter().map(|f| f.format().to_string()).collect();
        return Err(Error::NotSupportedByCamera {
            control: "format".into(),
            reason: format!(
                "no format matches the request; available fourccs: {}",
                available.into_iter().collect::<Vec<_>>().join(", ")
            ),
        });
    }

    let want_aspect = f64::from(want_w) / f64::from(want_h);
    let aspect_diff =
        |f: &CameraFormat| (f64::from(f.width()) / f64::from(f.height()) - want_aspect).abs();
    let best_aspect = candidates
        .iter()
        .map(|f| aspect_diff(f))
        .fold(f64::INFINITY, f64::min);
    if best_aspect > ASPECT_TOLERANCE {
        return Err(Error::NotSupportedByCamera {
            control: "format".into(),
            reason: format!(
                "no format within {:.0}% of the requested aspect ratio {want_w}x{want_h}",
                ASPECT_TOLERANCE * 100.0
            ),
        });
    }
    let tied: Vec<&CameraFormat> = candidates
        .into_iter()
        .filter(|f| aspect_diff(f) <= best_aspect + 1e-9)
        .collect();

    let want_area = u64::from(want_w) * u64::from(want_h);
    let area = |f: &CameraFormat| u64::from(f.width()) * u64::from(f.height());
    let chosen = tied
        .iter()
        .filter(|f| area(f) >= want_area)
        .min_by_key(|f| area(f))
        .copied()
        .or_else(|| tied.iter().max_by_key(|f| area(f)).copied())
        .ok_or_else(|| Error::Backend("no format candidates".into()))?;

    // The device may expose the same resolution + FourCC in several frame-rate
    // ranges. An explicit request is passed through exactly (the bindings
    // validate it against the real ranges); otherwise prefer the base rate,
    // then the highest advertised rate.
    let same_res: Vec<&CameraFormat> = tied
        .iter()
        .filter(|f| {
            f.width() == chosen.width()
                && f.height() == chosen.height()
                && f.format() == chosen.format()
        })
        .copied()
        .collect();
    let fps = match want_fps {
        Some(fps) => fps,
        None => same_res
            .iter()
            .find(|f| f.frame_rate() == base.frame_rate())
            .map(|f| f.frame_rate())
            .or_else(|| same_res.iter().map(|f| f.frame_rate()).max())
            .unwrap_or(base.frame_rate()),
    };
    Ok(CameraFormat::new_from(
        chosen.width(),
        chosen.height(),
        chosen.format(),
        fps,
    ))
}

fn format_descriptor(f: &CameraFormat) -> FormatDescriptor {
    FormatDescriptor {
        width: f.width(),
        height: f.height(),
        fps: f64::from(f.frame_rate()),
        fourcc: f.format().to_string(),
    }
}

pub struct NokhwaSession {
    camera: Option<Camera>,
    index: CameraIndex,
    label: String,
    /// The format request this session was opened/last set with. Comparing
    /// requests (not the device's active format) keeps repeated requests warm
    /// even when the device promotes fps or reports a canonical FourCC.
    applied: Option<FormatRequest>,
}

impl NokhwaSession {
    fn cam(&mut self) -> Result<&mut Camera> {
        // `record_video` frees the warm handle so the recorder can open the
        // device; the next capture on the same session reopens it lazily.
        if self.camera.is_none() {
            let formats = device_formats(&self.index)?;
            let mut camera = build_camera(&self.index, &formats, self.applied.as_ref(), None)?;
            camera.open_stream().map_err(map_err)?;
            self.camera = Some(camera);
        }
        self.camera
            .as_mut()
            .ok_or_else(|| Error::DeviceOffline("session closed".into()))
    }

    /// nokhwa's own control path (non-macOS). On macOS it is unusable: see
    /// `mod avf` for the bindings' broken setters.
    #[cfg(not(target_os = "macos"))]
    fn set_control_via_nokhwa(&mut self, id: &str, value: ControlValue) -> Result<()> {
        use nokhwa::utils::ControlValueSetter;
        let known = known_from_id(id).ok_or_else(|| Error::NotSupportedByCamera {
            control: id.to_string(),
            reason: "unknown control id".into(),
        })?;
        let camera = self.cam()?;
        let ctrl = camera
            .camera_control(known)
            .map_err(|_| Error::NotSupportedByCamera {
                control: id.to_string(),
                reason: "control not reported by this camera".into(),
            })?;
        let setter = match (ctrl.description(), &value) {
            (ControlValueDescription::Enum { possible, .. }, ControlValue::Bool(b))
                if is_mode_control(known) =>
            {
                if *b {
                    // Prefer continuous (2) — the proven capture.swift recipe.
                    if possible.contains(&2) {
                        ControlValueSetter::EnumValue(2)
                    } else {
                        ControlValueSetter::EnumValue(1)
                    }
                } else {
                    ControlValueSetter::EnumValue(0)
                }
            }
            (ControlValueDescription::Enum { .. }, ControlValue::Int(i)) => {
                ControlValueSetter::EnumValue(*i)
            }
            (ControlValueDescription::IntegerRange { .. }, ControlValue::Int(i)) => {
                ControlValueSetter::Integer(*i)
            }
            (ControlValueDescription::Integer { .. }, ControlValue::Int(i)) => {
                ControlValueSetter::Integer(*i)
            }
            (ControlValueDescription::FloatRange { .. }, ControlValue::Float(f)) => {
                ControlValueSetter::Float(*f)
            }
            (ControlValueDescription::FloatRange { .. }, ControlValue::Int(i)) => {
                ControlValueSetter::Float(*i as f64)
            }
            (ControlValueDescription::Float { .. }, ControlValue::Float(f)) => {
                ControlValueSetter::Float(*f)
            }
            (ControlValueDescription::Float { .. }, ControlValue::Int(i)) => {
                ControlValueSetter::Float(*i as f64)
            }
            (ControlValueDescription::Boolean { .. }, ControlValue::Bool(b)) => {
                ControlValueSetter::Boolean(*b)
            }
            (ControlValueDescription::String { .. }, ControlValue::Str(s)) => {
                ControlValueSetter::String(s.clone())
            }
            _ => {
                return Err(Error::InvalidParam(format!(
                    "control '{id}' does not accept value {value}"
                )))
            }
        };
        camera.set_camera_control(known, setter).map_err(map_err)
    }

    /// Best-effort reopen of the previous format after a failed format change.
    fn restore_camera(&mut self, format: CameraFormat) -> Result<()> {
        let mut camera = new_camera(&self.index, format)?;
        camera.open_stream().map_err(map_err)?;
        self.camera = Some(camera);
        Ok(())
    }
}

// SAFETY: `nokhwa::Camera` is `!Send` by default because an AVFoundation
// capture session is thread-affine. The registry never touches a session from
// two threads at once: it owns each `Box<dyn CameraSession + Send>` in a
// registry entry and runs every operation under the per-camera reservation, so
// the box is moved between blocking threads only while no operation is in
// flight. `camera-sync-impl` removes the marker; the exclusivity is what makes
// the move sound (plan §5). This assert fails to compile if the feature is lost.
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<NokhwaSession>();
};

impl CameraSession for NokhwaSession {
    fn active_format(&mut self) -> Result<ActiveFormat> {
        // Refresh from the device: sessions reset activeFormat on commit
        // (capture.swift finding) — the device is the source of truth.
        let refreshed = self.cam()?.refresh_camera_format().map_err(map_err)?;
        let mut active = active_from(refreshed);
        // nokhwa derives fps as the max of the format's advertised ranges, not
        // the configured frame duration; read the device's real duration.
        #[cfg(target_os = "macos")]
        if let Some(fps) = avf::active_fps(&self.index) {
            active.fps = fps;
            active.fps_estimated = false;
        }
        Ok(active)
    }

    fn controls(&mut self) -> Result<Vec<ControlDescriptor>> {
        self.cam()?
            .camera_controls()
            .map(|controls| controls.iter().filter_map(control_descriptor).collect())
            .map_err(map_err)
    }

    fn set_control(&mut self, id: &str, value: ControlValue) -> Result<()> {
        // Look the id up first so "this camera never had it" and "it exists but
        // is read-only" get different, honest codes (plan §6).
        let controls = self.controls()?;
        let Some(desc) = controls.iter().find(|c| c.id == id) else {
            return Err(Error::NotSupportedByCamera {
                control: id.to_string(),
                reason: "control not reported by this camera".into(),
            });
        };
        if !desc.manual_supported && !desc.auto_supported {
            return Err(Error::NotExposedByBackend {
                feature: id.to_string(),
            });
        }
        #[cfg(target_os = "macos")]
        {
            avf::set_control(&self.index, id, &value)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.set_control_via_nokhwa(id, value)
        }
    }

    fn set_format(&mut self, f: &FormatRequest) -> Result<ActiveFormat> {
        let formats = device_formats(&self.index)?;
        let current = self.cam()?.camera_format();
        // Resolve and validate the target before dropping the working camera.
        let chosen = choose_format(&formats, Some(f), Some(current))?;
        let old_applied = self.applied.clone();

        // Camera::set_camera_requset is unusable on 0.10.11/AVFoundation (it
        // goes through the broken compatible_* path) — rebuild the session with
        // the exact chosen format instead. One client per device: drop first.
        drop(self.camera.take());
        let mut camera = match new_camera(&self.index, chosen) {
            Ok(c) => c,
            Err(e) => {
                self.restore_camera(current).ok();
                return Err(e);
            }
        };
        if let Err(e) = camera.open_stream().map_err(map_err) {
            self.restore_camera(current).ok();
            return Err(e);
        }
        self.camera = Some(camera);
        self.applied = Some(f.clone());

        let active = match self.active_format() {
            Ok(active) => active,
            Err(e) => {
                self.applied = old_applied;
                self.restore_camera(current).ok();
                return Err(e);
            }
        };
        // The device is the source of truth: a request that silently landed on
        // another FourCC or frame rate is a rejection, not a success.
        let fourcc_ok = parse_fourcc(&active.fourcc).ok() == Some(chosen.format());
        let fps_ok = f.fps.is_none_or(|want| (active.fps - want).abs() < 1.0);
        if !fourcc_ok || !fps_ok {
            let err = if !fourcc_ok {
                Error::NotSupportedByCamera {
                    control: "fourcc".into(),
                    reason: format!(
                        "requested {} but the device applied {}",
                        chosen.format(),
                        active.fourcc
                    ),
                }
            } else {
                Error::NotSupportedByCamera {
                    control: "fps".into(),
                    reason: format!(
                        "requested {} fps but the device applied {}",
                        f.fps.unwrap_or_default(),
                        active.fps
                    ),
                }
            };
            self.applied = old_applied;
            if let Err(revert) = self.restore_camera(current) {
                tracing::warn!(error = %revert, "could not restore the previous format");
            }
            return Err(err);
        }
        Ok(active)
    }

    fn format_satisfied(&mut self, f: &FormatRequest) -> Result<bool> {
        // A repeated request is satisfied even when the device promoted fps or
        // reports a canonical FourCC; a partial request that the device's
        // actual format already satisfies must not force a rebuild either.
        if self
            .applied
            .as_ref()
            .is_some_and(|applied| crate::backend::format_requests_equal(applied, f))
        {
            return Ok(true);
        }
        Ok(crate::backend::format_request_matches(
            f,
            &self.active_format()?,
        ))
    }

    fn grab(&mut self) -> Result<Frame> {
        let grabbed = self.cam()?.frame().map_err(map_err);
        let buf = match grabbed {
            Ok(buf) => buf,
            // A read timeout on a device that no longer resolves is an unplug,
            // not a slow frame.
            Err(Error::GrabTimeout) if !device_alive(&self.index) => {
                return Err(Error::DeviceOffline(format!(
                    "camera '{}' stopped delivering frames and is no longer present",
                    self.label
                )))
            }
            Err(e) => return Err(e),
        };
        let res = buf.resolution();
        // The vendored bindings convert the sample buffer's PTS to a Unix
        // wall-clock duration, so the wrapper can compute the frame's real age
        // instead of stamping decode time.
        let captured_at = buf
            .capture_timestamp()
            .and_then(|ts| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|now| now.saturating_sub(ts))
            })
            .and_then(|age| Instant::now().checked_sub(age));
        let (rgb, width, height) = frame_to_rgb(
            buf.buffer(),
            res.width_x,
            res.height_y,
            buf.source_frame_format(),
        )?;
        Ok(Frame {
            rgb,
            width,
            height,
            captured_at: Instant::now(),
            timestamp: captured_at,
        })
    }

    fn flush(&mut self) -> Result<()> {
        // The vendored queue is one slot; one raw read empties it without
        // paying for RGB conversion.
        self.cam()?.frame_raw().map(|_| ()).map_err(map_err)
    }

    fn record_video(
        &mut self,
        req: &crate::backend::VideoRequest,
    ) -> Result<crate::backend::VideoRecording> {
        #[cfg(target_os = "macos")]
        {
            let format = match self.camera.as_ref() {
                Some(camera) => camera.camera_format(),
                None => choose_format(&device_formats(&self.index)?, self.applied.as_ref(), None)?,
            };
            // The dedicated recorder opens its own AVFoundation session; free
            // the device first so the camera is not opened twice.
            self.camera = None;
            let info = nokhwa::backends::capture::record_video(
                &self.index,
                format,
                &req.path,
                req.duration,
                req.settle,
                req.lock_exposure,
            )
            .map_err(map_err)?;
            Ok(crate::backend::VideoRecording {
                duration_ms: info.duration_ms,
                width: info.width,
                height: info.height,
                fps: info.fps,
                warm: false,
                exposure_locked: info.exposure_locked,
                exposure_lock_reason: info.exposure_lock_reason,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = req;
            Err(Error::NotExposedByBackend {
                feature: "capture_video".into(),
            })
        }
    }

    fn close(&mut self) -> Result<()> {
        if let Some(mut camera) = self.camera.take() {
            if let Err(e) = camera.stop_stream() {
                tracing::debug!(camera = %self.label, error = %e, "stop_stream failed");
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// macOS control writes (direct AVFoundation)
// ---------------------------------------------------------------------------

/// nokhwa-bindings-macos 0.2.4's `set_control` sends getter selectors
/// (`exposureMode:` instead of `setExposureMode:`) and never locks the device
/// for configuration. The resulting Objective-C exception unwinds through an
/// `extern "C"` shim and aborts the process on modern Rust. Every write we
/// expose therefore goes through this module: correct selectors, explicit
/// `lockForConfiguration`, and range checks *before* the call (an out-of-range
/// zoom or bias also raises an exception, which we must never trigger).
#[cfg(target_os = "macos")]
#[allow(unexpected_cfgs)] // objc 0.2's msg_send! probes `cargo-clippy`
mod avf {
    use super::{map_err, ControlValue, Error, Result};
    use nokhwa::utils::CameraIndex;
    use nokhwa_bindings_macos::AVCaptureDevice;
    use objc::runtime::{Object, BOOL, YES};
    use objc::{msg_send, sel, sel_impl};

    const LOCKED: i64 = 0;
    const AUTO: i64 = 1;
    const CONTINUOUS: i64 = 2;

    /// `CMTime` is ABI-stable: value / timescale seconds. Declared here to
    /// avoid a direct core-media dependency just for this read.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    /// The configured capture rate (`activeVideoMinFrameDuration`), not the
    /// maximum the format advertises.
    pub(super) fn active_fps(index: &CameraIndex) -> Option<f64> {
        let dev = AVCaptureDevice::new(index).ok()?;
        let duration: CMTime = unsafe { msg_send![dev.inner(), activeVideoMinFrameDuration] };
        if duration.value > 0 && duration.timescale > 0 {
            Some(f64::from(duration.timescale) / duration.value as f64)
        } else {
            None
        }
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Focus,
        Exposure,
        WhiteBalance,
    }

    impl Mode {
        fn id(self) -> &'static str {
            match self {
                Mode::Focus => "focus_auto",
                Mode::Exposure => "exposure_auto",
                Mode::WhiteBalance => "whitebalance_auto",
            }
        }
    }

    pub(super) fn set_control(index: &CameraIndex, id: &str, value: &ControlValue) -> Result<()> {
        let mut dev = AVCaptureDevice::new(index).map_err(map_err)?;
        match id {
            "focus_auto" => set_mode(&mut dev, Mode::Focus, value),
            "exposure_auto" => set_mode(&mut dev, Mode::Exposure, value),
            "whitebalance_auto" => set_mode(&mut dev, Mode::WhiteBalance, value),
            "focus_manual" => set_focus_lens_position(&mut dev, value),
            "zoom_digital" => set_zoom(&mut dev, value),
            "exposure_target_bias" => set_exposure_bias(&mut dev, value),
            // Readable but not writable through this backend yet: ISO and
            // exposure duration need the custom-exposure CMTime API, and the
            // boolean controls are device-managed. Reject honestly.
            _ => Err(Error::NotExposedByBackend {
                feature: id.to_string(),
            }),
        }
    }

    fn as_number(value: &ControlValue, id: &str) -> Result<f64> {
        match value {
            ControlValue::Int(i) => Ok(*i as f64),
            ControlValue::Float(f) => Ok(*f),
            _ => Err(Error::InvalidParam(format!(
                "control '{id}' expects a number"
            ))),
        }
    }

    fn as_bool(value: &ControlValue, id: &str) -> Result<bool> {
        match value {
            ControlValue::Bool(b) => Ok(*b),
            ControlValue::Int(i) => Ok(*i != 0),
            _ => Err(Error::InvalidParam(format!(
                "control '{id}' expects a boolean"
            ))),
        }
    }

    fn mode_supported(dev: &AVCaptureDevice, mode: Mode, value: i64) -> bool {
        let inner = dev.inner();
        let selector = match mode {
            Mode::Focus => sel!(isFocusModeSupported:),
            Mode::Exposure => sel!(isExposureModeSupported:),
            Mode::WhiteBalance => sel!(isWhiteBalanceModeSupported:),
        };
        if !dev.responds_to(selector) {
            return false;
        }
        let ok: BOOL = unsafe {
            match mode {
                Mode::Focus => msg_send![inner, isFocusModeSupported: value],
                Mode::Exposure => msg_send![inner, isExposureModeSupported: value],
                Mode::WhiteBalance => msg_send![inner, isWhiteBalanceModeSupported: value],
            }
        };
        ok == YES
    }

    fn read_mode(dev: &AVCaptureDevice, mode: Mode) -> i64 {
        let inner = dev.inner();
        unsafe {
            match mode {
                Mode::Focus => msg_send![inner, focusMode],
                Mode::Exposure => msg_send![inner, exposureMode],
                Mode::WhiteBalance => msg_send![inner, whiteBalanceMode],
            }
        }
    }

    /// Poll a read-back value until it lands within `tolerance` of `wanted`.
    /// Manual controls are asynchronous (lens movement, exposure bias), so a
    /// single immediate read would report a false rejection.
    fn wait_for_value(
        wanted: f64,
        tolerance: f64,
        control: &str,
        timeout: std::time::Duration,
        read: impl Fn() -> f64,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let actual = read();
            if (actual - wanted).abs() <= tolerance {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(Error::NotSupportedByCamera {
                    control: control.to_string(),
                    reason: format!("device reported {actual:.3} after setting {wanted:.3}"),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn set_mode(dev: &mut AVCaptureDevice, mode: Mode, value: &ControlValue) -> Result<()> {
        let on = as_bool(value, mode.id())?;
        let (setter, getter) = match mode {
            Mode::Focus => (sel!(setFocusMode:), sel!(focusMode)),
            Mode::Exposure => (sel!(setExposureMode:), sel!(exposureMode)),
            Mode::WhiteBalance => (sel!(setWhiteBalanceMode:), sel!(whiteBalanceMode)),
        };
        if !dev.responds_to(setter) || !dev.responds_to(getter) {
            return Err(Error::NotExposedByBackend {
                feature: mode.id().into(),
            });
        }
        let target = if on {
            if mode_supported(dev, mode, CONTINUOUS) {
                CONTINUOUS
            } else if mode_supported(dev, mode, AUTO) {
                AUTO
            } else {
                return Err(Error::NotSupportedByCamera {
                    control: mode.id().into(),
                    reason: "neither continuous nor auto mode is supported".into(),
                });
            }
        } else if mode_supported(dev, mode, LOCKED) {
            LOCKED
        } else {
            return Err(Error::NotSupportedByCamera {
                control: mode.id().into(),
                reason: "locked mode is not supported".into(),
            });
        };
        dev.lock().map_err(map_err)?;
        let inner = dev.inner();
        unsafe {
            match mode {
                Mode::Focus => {
                    let _: () = msg_send![inner, setFocusMode: target];
                }
                Mode::Exposure => {
                    let _: () = msg_send![inner, setExposureMode: target];
                }
                Mode::WhiteBalance => {
                    let _: () = msg_send![inner, setWhiteBalanceMode: target];
                }
            }
        }
        dev.unlock();
        let actual = read_mode(dev, mode);
        if actual != target {
            return Err(Error::NotSupportedByCamera {
                control: mode.id().into(),
                reason: format!("device reported mode {actual} after setting {target}"),
            });
        }
        Ok(())
    }

    fn set_focus_lens_position(dev: &mut AVCaptureDevice, value: &ControlValue) -> Result<()> {
        let pos = as_number(value, "focus_manual")?;
        if !(0.0..=1.0).contains(&pos) {
            return Err(Error::OutOfRange {
                control: "focus_manual".into(),
                value: pos.to_string(),
                range: "[0, 1]".into(),
            });
        }
        let supported: BOOL =
            unsafe { msg_send![dev.inner(), isLockingFocusWithCustomLensPositionSupported] };
        if supported != YES {
            return Err(Error::NotSupportedByCamera {
                control: "focus_manual".into(),
                reason: "locking focus with a custom lens position is not supported".into(),
            });
        }
        if !dev.responds_to(sel!(setFocusModeLockedWithLensPosition:completionHandler:))
            || !dev.responds_to(sel!(lensPosition))
        {
            return Err(Error::NotExposedByBackend {
                feature: "focus_manual".into(),
            });
        }
        dev.lock().map_err(map_err)?;
        let _: () = unsafe {
            msg_send![dev.inner(), setFocusModeLockedWithLensPosition: pos as f32 completionHandler: std::ptr::null_mut::<Object>()]
        };
        dev.unlock();
        let inner = dev.inner();
        wait_for_value(
            pos,
            0.05,
            "focus_manual",
            std::time::Duration::from_millis(500),
            || unsafe {
                let actual: f32 = msg_send![inner, lensPosition];
                f64::from(actual)
            },
        )
    }

    fn set_zoom(dev: &mut AVCaptureDevice, value: &ControlValue) -> Result<()> {
        let factor = as_number(value, "zoom_digital")?;
        if !dev.responds_to(sel!(setVideoZoomFactor:))
            || !dev.responds_to(sel!(videoZoomFactor))
            || !dev.responds_to(sel!(minAvailableVideoZoomFactor))
            || !dev.responds_to(sel!(maxAvailableVideoZoomFactor))
        {
            return Err(Error::NotExposedByBackend {
                feature: "zoom_digital".into(),
            });
        }
        let min: f64 = unsafe { msg_send![dev.inner(), minAvailableVideoZoomFactor] };
        let max: f64 = unsafe { msg_send![dev.inner(), maxAvailableVideoZoomFactor] };
        if !(min..=max).contains(&factor) {
            return Err(Error::OutOfRange {
                control: "zoom_digital".into(),
                value: factor.to_string(),
                range: format!("[{min}, {max}]"),
            });
        }
        dev.lock().map_err(map_err)?;
        let _: () = unsafe { msg_send![dev.inner(), setVideoZoomFactor: factor] };
        dev.unlock();
        let inner = dev.inner();
        wait_for_value(
            factor,
            0.01,
            "zoom_digital",
            std::time::Duration::from_millis(200),
            || unsafe {
                let actual: f64 = msg_send![inner, videoZoomFactor];
                actual
            },
        )
    }

    fn set_exposure_bias(dev: &mut AVCaptureDevice, value: &ControlValue) -> Result<()> {
        let bias = as_number(value, "exposure_target_bias")?;
        if !dev.responds_to(sel!(setExposureTargetBias:completionHandler:))
            || !dev.responds_to(sel!(exposureTargetBias))
            || !dev.responds_to(sel!(minExposureTargetBias))
            || !dev.responds_to(sel!(maxExposureTargetBias))
        {
            return Err(Error::NotExposedByBackend {
                feature: "exposure_target_bias".into(),
            });
        }
        let min: f32 = unsafe { msg_send![dev.inner(), minExposureTargetBias] };
        let max: f32 = unsafe { msg_send![dev.inner(), maxExposureTargetBias] };
        if !((min as f64)..=(max as f64)).contains(&bias) {
            return Err(Error::OutOfRange {
                control: "exposure_target_bias".into(),
                value: bias.to_string(),
                range: format!("[{min}, {max}]"),
            });
        }
        dev.lock().map_err(map_err)?;
        let _: () = unsafe {
            msg_send![dev.inner(), setExposureTargetBias: bias as f32 completionHandler: std::ptr::null_mut::<Object>()]
        };
        dev.unlock();
        let inner = dev.inner();
        wait_for_value(
            bias,
            0.1,
            "exposure_target_bias",
            std::time::Duration::from_millis(300),
            || unsafe {
                let actual: f32 = msg_send![inner, exposureTargetBias];
                f64::from(actual)
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Pixel conversion (plan §4: YUY2/I420-style converted here; MJPEG via image)
// ---------------------------------------------------------------------------

fn frame_to_rgb(data: &[u8], w: u32, h: u32, fmt: FrameFormat) -> Result<(Vec<u8>, u32, u32)> {
    let px = w as usize * h as usize;
    match fmt {
        FrameFormat::MJPEG => {
            // A camera (or a hostile device) can declare huge dimensions in
            // the JPEG header; bound decode before allocating (plan §3.4).
            let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
                .with_guessed_format()
                .map_err(|e| Error::Backend(format!("mjpeg probe: {e}")))?;
            let mut limits = image::Limits::default();
            limits.max_image_width = Some(8_192);
            limits.max_image_height = Some(8_192);
            limits.max_alloc = Some(256 * 1024 * 1024);
            reader.limits(limits);
            let img = reader
                .decode()
                .map_err(|e| Error::Backend(format!("mjpeg decode: {e}")))?;
            let rgb = img.to_rgb8();
            let (iw, ih) = (rgb.width(), rgb.height());
            Ok((rgb.into_raw(), iw, ih))
        }
        FrameFormat::YUYV => {
            if data.len() == px * 2 {
                Ok((yuy2_to_rgb(data, w, h), w, h))
            } else if data.len() == px * 3 / 2 {
                // macOS labels 420v/420f bi-planar buffers as YUYV (bindings quirk).
                Ok((nv12_to_rgb(data, w, h), w, h))
            } else {
                Err(Error::Backend(format!(
                    "YUYV-labelled buffer has {} bytes for {w}x{h} (expected {} or {})",
                    data.len(),
                    px * 2,
                    px * 3 / 2
                )))
            }
        }
        FrameFormat::NV12 => {
            if data.len() < px * 3 / 2 {
                return Err(Error::Backend(format!(
                    "NV12 buffer has {} bytes for {w}x{h} (expected at least {})",
                    data.len(),
                    px * 3 / 2
                )));
            }
            Ok((nv12_to_rgb(data, w, h), w, h))
        }
        FrameFormat::GRAY => {
            if data.len() < px {
                return Err(Error::Backend("gray buffer too small".into()));
            }
            let mut rgb = Vec::with_capacity(px * 3);
            for &y in &data[..px] {
                rgb.extend_from_slice(&[y, y, y]);
            }
            Ok((rgb, w, h))
        }
        FrameFormat::RAWRGB => {
            if data.len() < px * 3 {
                return Err(Error::Backend("rgb buffer too small".into()));
            }
            Ok((data[..px * 3].to_vec(), w, h))
        }
        FrameFormat::RAWBGR => {
            if data.len() < px * 3 {
                return Err(Error::Backend("bgr buffer too small".into()));
            }
            let mut rgb = data[..px * 3].to_vec();
            for chunk in rgb.as_chunks_mut::<3>().0 {
                chunk.swap(0, 2);
            }
            Ok((rgb, w, h))
        }
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// BT.601 limited-range YUV → RGB (the 420v/yuvs convention).
#[inline]
fn yuv_to_rgb(y: u8, u: u8, v: u8) -> [u8; 3] {
    let c = i32::from(y) - 16;
    let d = i32::from(u) - 128;
    let e = i32::from(v) - 128;
    [
        clamp_u8((298 * c + 409 * e + 128) >> 8),
        clamp_u8((298 * c - 100 * d - 208 * e + 128) >> 8),
        clamp_u8((298 * c + 516 * d + 128) >> 8),
    ]
}

fn yuy2_to_rgb(data: &[u8], _w: u32, _h: u32) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(data.len() / 2 * 3);
    for chunk in data.as_chunks::<4>().0 {
        let (y0, u, y1, v) = (chunk[0], chunk[1], chunk[2], chunk[3]);
        rgb.extend_from_slice(&yuv_to_rgb(y0, u, v));
        rgb.extend_from_slice(&yuv_to_rgb(y1, u, v));
    }
    rgb
}

fn nv12_to_rgb(data: &[u8], w: u32, h: u32) -> Vec<u8> {
    let w_us = w as usize;
    let h_us = h as usize;
    let px = w_us * h_us;
    let (y_plane, uv_plane) = data.split_at(px.min(data.len()));
    let mut rgb = Vec::with_capacity(px * 3);
    for row in 0..h_us {
        for col in 0..w_us {
            let y = *y_plane.get(row * w_us + col).unwrap_or(&16);
            let uv_idx = (row / 2) * w_us + (col / 2) * 2;
            let (u, v) = if uv_idx + 1 < uv_plane.len() {
                (uv_plane[uv_idx], uv_plane[uv_idx + 1])
            } else {
                (128, 128)
            };
            rgb.extend_from_slice(&yuv_to_rgb(y, u, v));
        }
    }
    rgb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_ids_roundtrip() {
        let brightness_id = if cfg!(target_os = "macos") {
            "iso"
        } else {
            "brightness"
        };
        for (known, id) in [
            (KnownCameraControl::Brightness, brightness_id),
            (KnownCameraControl::Exposure, "exposure_auto"),
            (KnownCameraControl::Focus, "focus_auto"),
            (KnownCameraControl::WhiteBalance, "whitebalance_auto"),
            (KnownCameraControl::Zoom, "zoom_digital"),
        ] {
            assert_eq!(control_id(known), Some(id));
            assert_eq!(known_from_id(id), Some(known));
        }
        assert_eq!(known_from_id("nope"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_control_ids_follow_real_semantics() {
        // The bindings' enum names are misleading on macOS: Brightness is ISO,
        // Gamma is exposure duration, Iris is the read-only lens aperture.
        assert_eq!(control_id(KnownCameraControl::Brightness), Some("iso"));
        // Exposure duration is raw CMTime units without a timescale — not
        // advertised (see control_id).
        assert_eq!(control_id(KnownCameraControl::Gamma), None);
        assert_eq!(control_id(KnownCameraControl::Iris), Some("lens_aperture"));
        assert_eq!(
            control_id(KnownCameraControl::Other(1)),
            Some("focus_manual")
        );
        assert_eq!(control_id(KnownCameraControl::Other(5)), Some("torch"));
        assert_eq!(control_id(KnownCameraControl::Other(0)), None); // POI
        assert_eq!(known_from_id("iso"), Some(KnownCameraControl::Brightness));
        assert_eq!(known_from_id("torch"), Some(KnownCameraControl::Other(5)));
    }

    #[test]
    fn fourcc_aliases() {
        assert_eq!(parse_fourcc("MJPG").unwrap(), FrameFormat::MJPEG);
        assert_eq!(parse_fourcc("mjpeg").unwrap(), FrameFormat::MJPEG);
        assert_eq!(parse_fourcc("YUY2").unwrap(), FrameFormat::YUYV);
        assert!(matches!(parse_fourcc("I420"), Err(Error::InvalidParam(_))));
    }

    #[test]
    fn yuy2_conversion_neutral_chroma_is_gray() {
        // Two pixels: Y=126 (≈ mid-gray after limited-range expansion), U=V=128.
        let data = [126u8, 128, 126, 128];
        let rgb = yuy2_to_rgb(&data, 2, 1);
        assert_eq!(rgb.len(), 6);
        let r = rgb[0];
        assert!((r as i32 - 128).abs() <= 4, "expected near-gray, got {r}");
        assert_eq!(rgb[0], rgb[1]);
        assert_eq!(rgb[1], rgb[2]);
    }

    #[test]
    fn nv12_conversion_neutral_chroma_is_gray() {
        // 2x2: Y plane [126,126,126,126], UV plane [128,128].
        let data = [126u8, 126, 126, 126, 128, 128];
        let rgb = nv12_to_rgb(&data, 2, 2);
        assert_eq!(rgb.len(), 12);
        for px in rgb.as_chunks::<3>().0 {
            assert!((px[0] as i32 - 128).abs() <= 4);
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
        }
    }

    #[test]
    fn gray_expands_to_rgb() {
        let data = [0u8, 128, 255, 64];
        let rgb = frame_to_rgb(&data, 2, 2, FrameFormat::GRAY).unwrap().0;
        assert_eq!(rgb, vec![0, 0, 0, 128, 128, 128, 255, 255, 255, 64, 64, 64]);
    }

    #[test]
    fn rawbgr_swaps_channels() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let rgb = frame_to_rgb(&data, 2, 1, FrameFormat::RAWBGR).unwrap().0;
        assert_eq!(rgb, vec![30, 20, 10, 60, 50, 40]);
    }

    #[test]
    fn yuyv_size_disambiguates_nv12() {
        // 2x2 YUY2 = 8 bytes; 2x2 NV12 = 6 bytes. Both labelled YUYV.
        let yuy2 = vec![126u8; 8];
        assert_eq!(
            frame_to_rgb(&yuy2, 2, 2, FrameFormat::YUYV)
                .unwrap()
                .0
                .len(),
            12
        );
        let nv12 = vec![126u8; 6];
        assert_eq!(
            frame_to_rgb(&nv12, 2, 2, FrameFormat::YUYV)
                .unwrap()
                .0
                .len(),
            12
        );
    }

    #[test]
    fn error_mapping() {
        assert!(matches!(
            map_err(NokhwaError::OpenDeviceError(
                "0".into(),
                "User denied camera permission".into()
            )),
            Error::TccDenied
        ));
        assert!(matches!(
            map_err(NokhwaError::SetPropertyError {
                property: "ExposureMode".into(),
                value: "0".into(),
                error: "Read Only".into()
            }),
            Error::NotSupportedByCamera { .. }
        ));
        assert!(matches!(
            map_err(NokhwaError::SetPropertyError {
                property: "Zoom".into(),
                value: "9".into(),
                error: "Failed to verify value".into()
            }),
            Error::OutOfRange { .. }
        ));
        assert!(matches!(
            map_err(NokhwaError::ReadFrameError("timeout".into())),
            Error::GrabTimeout
        ));
    }

    #[test]
    fn custom_exposure_mode_maps_to_false_and_has_no_default() {
        let control = CameraControl::new(
            KnownCameraControl::Exposure,
            "exposure".into(),
            ControlValueDescription::Enum {
                value: 3,
                possible: vec![0, 1, 2, 3],
                default: 1,
            },
            vec![],
            true,
        );
        let d = control_descriptor(&control).expect("exposure descriptor");
        assert_eq!(d.id, "exposure_auto");
        assert_eq!(d.current, Some(ControlValue::Bool(false)));
        assert_eq!(d.default, None);
        assert!(d.auto_supported);
        assert!(d.manual_supported);
    }

    #[test]
    fn degenerate_float_range_is_not_advertised_as_writable() {
        let control = CameraControl::new(
            KnownCameraControl::Zoom,
            "Zoom".into(),
            ControlValueDescription::FloatRange {
                min: 0.0,
                max: 0.0,
                value: 0.0,
                step: 1.0,
                default: f32::MAX as f64,
            },
            vec![],
            true,
        );
        let d = control_descriptor(&control).expect("zoom descriptor");
        assert_eq!(d.id, "zoom_digital");
        assert_eq!(d.range, None);
        assert_eq!(d.default, None);
        assert!(!d.manual_supported);
        assert_eq!(d.current, Some(ControlValue::Float(0.0)));
    }

    #[test]
    fn usable_float_range_stays_writable() {
        let control = CameraControl::new(
            KnownCameraControl::Zoom,
            "Zoom".into(),
            ControlValueDescription::FloatRange {
                min: 1.0,
                max: 4.0,
                value: 1.0,
                step: 0.1,
                default: 1.0,
            },
            vec![],
            true,
        );
        let d = control_descriptor(&control).expect("zoom descriptor");
        assert_eq!(
            d.range,
            Some(Range {
                min: 1.0,
                max: 4.0,
                step: Some(0.1),
            })
        );
        assert_eq!(d.default, Some(ControlValue::Float(1.0)));
        assert!(d.manual_supported);
    }

    #[test]
    fn advertised_fps_is_marked_estimated_until_verified() {
        let active = active_from(fmt(1280, 720, 30, FrameFormat::YUYV));
        assert!(active.fps_estimated);
        assert_eq!(active.fps, 30.0);
    }

    fn fmt(w: u32, h: u32, fps: u32, fourcc: FrameFormat) -> CameraFormat {
        CameraFormat::new_from(w, h, fourcc, fps)
    }

    fn request(width: u32, height: u32, fps: Option<f64>) -> FormatRequest {
        FormatRequest {
            width: Some(width),
            height: Some(height),
            fps,
            fourcc: None,
        }
    }

    #[test]
    fn format_selection_prefers_aspect_over_vga() {
        // The plan's canonical case: a 1280x720 request on a 1080p+VGA camera
        // must choose 1080p, not the numerically closer VGA.
        let formats = vec![
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(640, 480, 30, FrameFormat::YUYV),
        ];
        let chosen = choose_format(&formats, Some(&request(1280, 720, None)), None).unwrap();
        assert_eq!((chosen.width(), chosen.height()), (1920, 1080));
    }

    #[test]
    fn format_selection_prefers_smallest_covering_area() {
        let formats = vec![
            fmt(3840, 2160, 30, FrameFormat::YUYV),
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(1280, 720, 30, FrameFormat::YUYV),
        ];
        let chosen = choose_format(&formats, Some(&request(1600, 900, None)), None).unwrap();
        assert_eq!((chosen.width(), chosen.height()), (1920, 1080));
        let chosen = choose_format(&formats, Some(&request(2560, 1440, None)), None).unwrap();
        assert_eq!((chosen.width(), chosen.height()), (3840, 2160));
        let chosen = choose_format(&formats, Some(&request(640, 360, None)), None).unwrap();
        assert_eq!((chosen.width(), chosen.height()), (1280, 720));
        // Nothing at or above the request: take the largest available.
        let chosen = choose_format(&formats, Some(&request(4096, 2304, None)), None).unwrap();
        assert_eq!((chosen.width(), chosen.height()), (3840, 2160));
    }

    #[test]
    fn format_selection_rejects_wrong_aspect() {
        let formats = vec![fmt(640, 480, 30, FrameFormat::YUYV)];
        let err = choose_format(&formats, Some(&request(1280, 720, None)), None).unwrap_err();
        assert!(matches!(err, Error::NotSupportedByCamera { .. }));
    }

    #[test]
    fn partial_width_preserves_the_base_aspect() {
        let formats = vec![
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(640, 480, 30, FrameFormat::YUYV),
        ];
        let req = FormatRequest {
            width: Some(1280),
            height: None,
            fps: None,
            fourcc: None,
        };
        let chosen = choose_format(&formats, Some(&req), None).unwrap();
        // 1280 at the base 16:9 implies 720; 1080p is the smallest cover.
        assert_eq!((chosen.width(), chosen.height()), (1920, 1080));
    }

    #[test]
    fn explicit_fps_is_passed_through_exactly() {
        let formats = vec![
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(1920, 1080, 60, FrameFormat::YUYV),
        ];
        let chosen = choose_format(&formats, Some(&request(1920, 1080, Some(45.0))), None).unwrap();
        assert_eq!(chosen.frame_rate(), 45);
        assert_eq!((chosen.width(), chosen.height()), (1920, 1080));
    }

    #[test]
    fn omitted_fps_prefers_base_then_max() {
        let formats = vec![
            fmt(1920, 1080, 15, FrameFormat::YUYV),
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(1920, 1080, 60, FrameFormat::YUYV),
        ];
        let chosen = choose_format(&formats, Some(&request(1920, 1080, None)), None).unwrap();
        assert_eq!(chosen.frame_rate(), 30);

        let only_endpoints = vec![
            fmt(1920, 1080, 15, FrameFormat::YUYV),
            fmt(1920, 1080, 60, FrameFormat::YUYV),
        ];
        let chosen =
            choose_format(&only_endpoints, Some(&request(1920, 1080, None)), None).unwrap();
        assert_eq!(chosen.frame_rate(), 60);
    }

    #[test]
    fn fourcc_filter_selects_the_requested_codec() {
        let formats = vec![
            fmt(1920, 1080, 30, FrameFormat::YUYV),
            fmt(1920, 1080, 30, FrameFormat::MJPEG),
        ];
        let req = FormatRequest {
            width: Some(1920),
            height: Some(1080),
            fps: None,
            fourcc: Some("MJPG".into()),
        };
        let chosen = choose_format(&formats, Some(&req), None).unwrap();
        assert_eq!(chosen.format(), FrameFormat::MJPEG);
    }
}
