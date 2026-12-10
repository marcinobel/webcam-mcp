//! rmcp server wiring (plan §3, §6, §8) — the six MCP tools.
//!
//! - `#[tool_router]`/`#[tool_handler]`; all rmcp types stay isolated here.
//! - Every tool declares an `outputSchema` (from `tools::schema`) and returns
//!   `structuredContent` with a mirrored text block; `capture_photo` adds the
//!   inline image.
//! - Device failures come back as an `isError: true` text block carrying
//!   `{error: {code, message}}` — the single §4 vocabulary. Errors carry no
//!   `structuredContent`, so they never violate a tool's success schema.
//! - stdout is the MCP stdio channel: `tracing` goes to stderr only.

use crate::audit::{AuditLog, CaptureAudit};
use crate::backend::{Error, Frame};
use crate::imageio::CaptureDir;
use crate::pipeline::{self, CaptureRequest, SettleConfig};
use crate::registry::{CameraStatus, Registry};
use crate::tools::schema::{
    CameraInfo, CaptureManyArgs, CaptureManyItem, CaptureManyOutput, CapturePhotoArgs,
    CapturePhotoOutput, CaptureSequenceArgs, CaptureSequenceOutput, CaptureVideoArgs,
    CaptureVideoOutput, CloseCameraArgs, CloseCameraOutput, DeleteCaptureArgs, DeleteCaptureOutput,
    ErrorInfo, ExtractFramesArgs, ExtractFramesOutput, ExtractedFrameOutput, GetCameraSettingsArgs,
    GetCameraSettingsOutput, ListCamerasArgs, ListCamerasOutput, ListCapturesArgs,
    ListCapturesOutput, OpenCameraArgs, OpenCameraOutput, RejectedControl, SequenceFrame,
    SetCameraLabelArgs, SetCameraLabelOutput, SetCameraSettingsArgs, SetCameraSettingsOutput,
    UnsupportedControl, VideoFrame, VideoInfoArgs, VideoInfoOutput, WaitForChangeArgs,
    WaitForChangeOutput,
};
use base64::Engine;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Resource};
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use std::sync::Arc;

pub struct WebcamServer {
    registry: Arc<Registry>,
    captures: Arc<CaptureDir>,
    audit: Arc<AuditLog>,
    settle: SettleConfig,
    /// Backend provenance for capture metadata, e.g. "nokhwa-avf".
    source: String,
}

impl WebcamServer {
    pub fn new(
        registry: Arc<Registry>,
        captures: Arc<CaptureDir>,
        audit: Arc<AuditLog>,
        settle: SettleConfig,
        source: impl Into<String>,
    ) -> Self {
        Self {
            registry,
            captures,
            audit,
            settle,
            source: source.into(),
        }
    }

    /// Startup enumeration may still be running (TCC prompt). Tools answer
    /// `tcc_pending` instead of blocking the MCP handshake.
    async fn ensure_ready(&self) -> crate::backend::Result<()> {
        self.registry
            .ensure_ready(std::time::Duration::from_secs(2))
            .await
    }
}

fn schema_arc<T: schemars::JsonSchema>() -> Arc<serde_json::Map<String, serde_json::Value>> {
    let schema = schemars::schema_for!(T);
    let value = serde_json::to_value(schema).expect("schema serializes");
    Arc::new(value.as_object().expect("schema is an object").clone())
}

/// schemars 1 does not emit `maxProperties` for maps, so the controls cap is
/// declared explicitly in every tool input schema that accepts a controls map.
fn annotate_controls_cap(v: &mut serde_json::Value) {
    fn walk(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                if map.contains_key("additionalProperties") {
                    map.insert(
                        "maxProperties".into(),
                        serde_json::json!(crate::tools::schema::CONTROLS_MAX),
                    );
                }
                for child in map.values_mut() {
                    walk(child);
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item);
                }
            }
            _ => {}
        }
    }
    if let Some(controls) = v
        .get_mut("properties")
        .and_then(|p| p.as_object_mut())
        .and_then(|p| p.get_mut("controls"))
    {
        walk(controls);
    }
}

/// Input schema identical to rmcp's `Parameters<T>` default, plus the controls
/// cap. Used via `#[tool(input_schema = ...)]`.
fn input_schema_arc<T: schemars::JsonSchema + std::any::Any>(
) -> Arc<serde_json::Map<String, serde_json::Value>> {
    let schema =
        rmcp::handler::server::common::schema_for_input::<T>().expect("input schema serializes");
    let mut value = serde_json::Value::Object((*schema).clone());
    annotate_controls_cap(&mut value);
    Arc::new(value.as_object().expect("schema is an object").clone())
}

fn ok_json<T: serde::Serialize>(value: T) -> CallToolResult {
    CallToolResult::structured(serde_json::to_value(value).expect("serializable output"))
}

fn evenly_spaced_times(duration_ms: u64, count: u32) -> Vec<u64> {
    (1..=count)
        .map(|i| duration_ms.saturating_mul(u64::from(i)) / (u64::from(count) + 1))
        .collect()
}

fn file_uri(path: &std::path::Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

fn tool_error(e: &Error) -> CallToolResult {
    let payload = serde_json::json!({
        "error": { "code": e.code(), "message": e.to_string() }
    });
    CallToolResult::error(vec![ContentBlock::text(payload.to_string())])
}

struct Captured {
    out: CapturePhotoOutput,
    jpeg: Vec<u8>,
    frame: Frame,
}

struct VideoProbe {
    duration_ms: u64,
    width: u32,
    height: u32,
    fps: f64,
}

impl WebcamServer {
    /// Shared capture path for `capture_photo`, `capture_many`, and
    /// `wait_for_change`: resolve, run the settling pipeline, crop, measure,
    /// encode, save, audit. The caller turns `Captured` into an MCP result.
    async fn capture_internal(
        &self,
        args: &CapturePhotoArgs,
        tool: &'static str,
    ) -> crate::backend::Result<Captured> {
        self.capture_internal_suffixed(args, tool, None).await
    }

    async fn capture_internal_suffixed(
        &self,
        args: &CapturePhotoArgs,
        tool: &'static str,
        suffix: Option<&str>,
    ) -> crate::backend::Result<Captured> {
        let summary = self.registry.resolve(&args.camera).await?;
        let settle = SettleConfig {
            settle_ms: args.effective_settle_ms(),
            ..self.settle.clone()
        };
        let req = CaptureRequest {
            format: args.format.clone(),
            controls: args
                .controls
                .as_ref()
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default(),
            lock_exposure: args.effective_lock_exposure(),
            pinned_modes: self.registry.auto_modes_pinned(&summary.name).await,
        };
        let max_inline = args.effective_max_inline_width();
        let save = args.effective_save();
        let inline = args.effective_inline();
        let persist = args.persist_controls;
        let requested_controls = req.controls.clone();

        let (outcome, _) = self
            .registry
            .capture_settling_with_format(
                &summary.name,
                args.format.clone(),
                move |session, warm| pipeline::run_capture(session, warm, &req, &settle),
            )
            .await?;

        if persist {
            let values: Vec<(String, crate::backend::ControlValue)> = outcome
                .controls_applied
                .iter()
                .filter_map(|id| {
                    requested_controls
                        .iter()
                        .find(|(k, _)| k == id)
                        .map(|(k, v)| (k.clone(), v.clone()))
                })
                .collect();
            self.registry.persist_controls(&summary.name, &values).await;
        }

        // Stamp before encoding; encoding can take hundreds of ms at 4K.
        let captured_at = chrono::Utc::now();
        let frame_age_ms = outcome.frame.timestamp.map(|ts| {
            std::time::Instant::now()
                .saturating_duration_since(ts)
                .as_millis() as u64
        });
        let frame = outcome.frame;
        let captures = self.captures.clone();
        let name = summary.name.clone();
        let suffix = suffix.map(str::to_string);
        let region = args.region;
        let encoded = tokio::task::spawn_blocking(move || {
            let frame = crate::imageio::crop_frame(&frame, region)?;
            let stats = crate::imageio::frame_stats(&frame);
            let (jpeg, inline_width) = if inline {
                crate::imageio::encode_jpeg_inline(&frame, max_inline)?
            } else {
                (Vec::new(), 0)
            };
            let file_path = if save {
                let stem = format!(
                    "{}_{}{}",
                    name,
                    chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ"),
                    suffix.as_deref().unwrap_or("")
                );
                Some(captures.write_png(&frame, &stem)?.display().to_string())
            } else {
                None
            };
            Ok::<_, Error>((jpeg, inline_width, file_path, frame, stats))
        })
        .await;
        let (jpeg, inline_width, file_path, frame, stats) = match encoded {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(Error::Backend(format!("encode task panicked: {e}"))),
        };

        let apply_errors = self.registry.take_apply_errors(&summary.name);
        self.audit.append(&CaptureAudit {
            timestamp: captured_at.to_rfc3339(),
            tool,
            camera: &summary.name,
            file_path: file_path.as_deref(),
            inline_width,
        });
        let out = CapturePhotoOutput {
            camera: summary.name,
            file_path,
            saved: save,
            actual_width: outcome.actual_format.width,
            actual_height: outcome.actual_format.height,
            output_width: frame.width,
            output_height: frame.height,
            region,
            fourcc: outcome.actual_format.fourcc.clone(),
            fps: outcome.actual_format.fps,
            fps_estimated: outcome.actual_format.fps_estimated,
            settle_ms_used: outcome.settle_ms_used,
            frame_age_ms,
            mean_luma: stats.mean_luma,
            sharpness: stats.sharpness,
            warm: outcome.warm,
            exposure_lock_requested: outcome.exposure_lock_requested,
            exposure_locked: outcome.exposure_locked,
            exposure_lock_reason: outcome.exposure_lock_reason,
            controls_applied: outcome.controls_applied,
            controls_rejected: outcome
                .controls_rejected
                .into_iter()
                .map(|(id, code)| RejectedControl { id, code })
                .collect(),
            apply_errors,
            inline_width,
            timestamp: captured_at.to_rfc3339(),
            source: self.source.clone(),
        };
        Ok(Captured { out, jpeg, frame })
    }
}

#[cfg(target_os = "macos")]
impl WebcamServer {
    /// Decode the requested timestamps, compute quality metrics, and encode
    /// inline JPEGs. Runs off the reactor; the frames are already downscaled.
    async fn extract_frames_from_file(
        &self,
        path: std::path::PathBuf,
        times_ms: Vec<u64>,
        max_width: u32,
        inline: bool,
    ) -> crate::backend::Result<(Vec<ExtractedFrameOutput>, Vec<Vec<u8>>)> {
        let path_str = path.to_string_lossy().to_string();
        let decoded = tokio::task::spawn_blocking(move || {
            nokhwa_bindings_macos::extract_video_frames(&path_str, &times_ms, max_width)
        })
        .await
        .map_err(|e| Error::Backend(format!("video decode task: {e}")))?
        .map_err(|e| Error::Backend(format!("video decode: {e}")))?;

        let mut out = Vec::with_capacity(decoded.len());
        let mut jpegs = Vec::with_capacity(decoded.len());
        for (index, f) in decoded.into_iter().enumerate() {
            let frame = Frame {
                rgb: f.rgb,
                width: f.width,
                height: f.height,
                captured_at: std::time::Instant::now(),
                timestamp: None,
            };
            let stats = crate::imageio::frame_stats(&frame);
            let (jpeg, inline_width) = if inline {
                crate::imageio::encode_jpeg_inline(&frame, max_width)?
            } else {
                (Vec::new(), 0)
            };
            out.push(ExtractedFrameOutput {
                index: index as u32,
                timestamp_ms: f.timestamp_ms,
                width: f.width,
                height: f.height,
                mean_luma: stats.mean_luma,
                sharpness: stats.sharpness,
                inline_width,
            });
            if inline {
                jpegs.push(jpeg);
            }
        }
        Ok((out, jpegs))
    }

    async fn probe_video_file(
        &self,
        path: std::path::PathBuf,
    ) -> crate::backend::Result<VideoProbe> {
        let path_str = path.to_string_lossy().to_string();
        let info =
            tokio::task::spawn_blocking(move || nokhwa_bindings_macos::probe_video(&path_str))
                .await
                .map_err(|e| Error::Backend(format!("video probe task: {e}")))?
                .map_err(|e| Error::Backend(format!("video probe: {e}")))?;
        Ok(VideoProbe {
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            fps: info.fps,
        })
    }
}

#[cfg(not(target_os = "macos"))]
impl WebcamServer {
    async fn extract_frames_from_file(
        &self,
        _path: std::path::PathBuf,
        _times_ms: Vec<u64>,
        _max_width: u32,
        _inline: bool,
    ) -> crate::backend::Result<(Vec<ExtractedFrameOutput>, Vec<Vec<u8>>)> {
        Err(Error::NotExposedByBackend {
            feature: "video".into(),
        })
    }

    async fn probe_video_file(
        &self,
        _path: std::path::PathBuf,
    ) -> crate::backend::Result<VideoProbe> {
        Err(Error::NotExposedByBackend {
            feature: "video".into(),
        })
    }
}

#[tool_router]
impl WebcamServer {
    #[tool(
        name = "list_cameras",
        description = "List cameras known to the server: registry name, identity, status, semantic label, top formats (cap 8; formats_truncated tells when more exist), and exposed/writable control ids.",
        output_schema = schema_arc::<ListCamerasOutput>()
    )]
    async fn list_cameras(&self, Parameters(_args): Parameters<ListCamerasArgs>) -> CallToolResult {
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        // Replug / permission grant recovery, at most once per second.
        let _ = self.registry.refresh_throttled().await;
        if self.registry.tcc_denied().await {
            return tool_error(&Error::TccDenied);
        }
        let summaries = self.registry.list().await;
        let labels = self.registry.profile_labels().await;
        let mut cameras = Vec::with_capacity(summaries.len());
        for s in summaries {
            let (
                formats_top,
                formats_total,
                formats_truncated,
                controls_supported,
                controls_writable,
                capabilities_error,
            ) = if s.status == CameraStatus::Offline {
                (Vec::new(), 0, false, Vec::new(), Vec::new(), None)
            } else {
                match self.registry.capabilities(&s.name).await {
                    Ok(caps) => {
                        let formats_total = caps.formats.len();
                        let mut formats = caps.formats.clone();
                        formats
                            .sort_by_key(|f| std::cmp::Reverse(f.width as u64 * f.height as u64));
                        formats.truncate(8);
                        let formats_truncated = formats_total > formats.len();
                        let controls_supported =
                            caps.controls.iter().map(|c| c.id.clone()).collect();
                        let controls_writable = caps
                            .controls
                            .iter()
                            .filter(|c| c.manual_supported || c.auto_supported)
                            .map(|c| c.id.clone())
                            .collect();
                        (
                            formats,
                            formats_total,
                            formats_truncated,
                            controls_supported,
                            controls_writable,
                            None,
                        )
                    }
                    Err(e) => {
                        tracing::warn!(camera = %s.name, error = %e, "capabilities probe failed");
                        (
                            Vec::new(),
                            0,
                            false,
                            Vec::new(),
                            Vec::new(),
                            Some(e.to_string()),
                        )
                    }
                }
            };
            let notes = if s.unique_string.is_none() {
                Some("no unique id reported; identity bound by name + last index".into())
            } else {
                None
            };
            cameras.push(CameraInfo {
                name: s.name.clone(),
                human_name: s.human_name,
                backend: s.backend,
                unique_string: s.unique_string,
                index: s.index,
                status: s.status,
                label: labels.get(&s.name).cloned(),
                formats_top,
                formats_total,
                formats_truncated,
                controls_supported,
                controls_writable,
                capabilities_error,
                notes,
            });
        }
        ok_json(ListCamerasOutput { cameras })
    }

    #[tool(
        name = "open_camera",
        description = "Pre-warm a camera session without capturing: applies an optional format, converges for settle_ms, and returns the actual format + current controls. Starts the camera stream (and its LED).",
        output_schema = schema_arc::<OpenCameraOutput>()
    )]
    async fn open_camera(&self, Parameters(args): Parameters<OpenCameraArgs>) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
        let settle_ms = args.effective_settle_ms();
        let format = args.format.clone();
        let pinned = self.registry.auto_modes_pinned(&summary.name).await;
        let result = self
            .registry
            .capture_settling_with_format(&summary.name, format.clone(), move |session, warm| {
                let mut rebuilt = false;
                if let Some(f) = &format {
                    if !session.format_satisfied(f)? {
                        session.set_format(f)?;
                        rebuilt = true;
                    }
                }
                // A format rebuild invalidates the settled state, so it is a
                // cold pre-warm even when the session object was warm.
                let still_warm = warm && !rebuilt;
                let used = if still_warm {
                    0
                } else {
                    pipeline::settle_only(session, settle_ms, &pinned)?
                };
                let actual = session.active_format()?;
                let controls = session.controls()?;
                Ok((actual, controls, used, still_warm))
            })
            .await;
        match result {
            Ok(((actual_format, controls_current, settle_ms_used, warm), _)) => {
                let apply_errors = self.registry.take_apply_errors(&summary.name);
                ok_json(OpenCameraOutput {
                    name: summary.name,
                    actual_format,
                    settle_ms_used,
                    warm,
                    controls_current,
                    apply_errors,
                })
            }
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "capture_photo",
        description = "Capture one still: optional format/control/region overrides, settle + exposure lock, inline JPEG, optional full-resolution PNG, and mean_luma/sharpness metrics.",
        input_schema = input_schema_arc::<Parameters<CapturePhotoArgs>>(),
        output_schema = schema_arc::<CapturePhotoOutput>()
    )]
    async fn capture_photo(
        &self,
        Parameters(args): Parameters<CapturePhotoArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        match self.capture_internal(&args, "capture_photo").await {
            Ok(captured) => {
                let mut result = ok_json(captured.out);
                // Image first so the model sees it before the metadata block.
                if args.effective_inline() {
                    result.content.insert(
                        0,
                        ContentBlock::image(
                            base64::engine::general_purpose::STANDARD.encode(&captured.jpeg),
                            "image/jpeg",
                        ),
                    );
                }
                result
            }
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "capture_many",
        description = "Capture 1..=8 cameras in one call with shared format/controls/region. Returns per-camera metadata and attaches up to four inline JPEGs; per-camera failures do not abort the batch.",
        input_schema = input_schema_arc::<Parameters<CaptureManyArgs>>(),
        output_schema = schema_arc::<CaptureManyOutput>()
    )]
    async fn capture_many(&self, Parameters(args): Parameters<CaptureManyArgs>) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let inline = args.effective_inline();
        let mut items = Vec::with_capacity(args.cameras.len());
        let mut images = Vec::new();
        let mut included = 0usize;
        for camera in &args.cameras {
            let include_inline = inline && included < 4;
            let one = CapturePhotoArgs {
                camera: camera.clone(),
                format: args.format.clone(),
                controls: args.controls.clone(),
                persist_controls: args.persist_controls,
                lock_exposure: Some(args.effective_lock_exposure()),
                settle_ms: Some(args.effective_settle_ms()),
                max_inline_width: Some(args.effective_max_inline_width()),
                save: Some(args.effective_save()),
                inline: Some(include_inline),
                region: args.region,
            };
            match self.capture_internal(&one, "capture_many").await {
                Ok(captured) => {
                    if include_inline {
                        images.push(captured.jpeg);
                        included += 1;
                    }
                    items.push(CaptureManyItem {
                        camera: camera.clone(),
                        ok: true,
                        capture: Some(captured.out),
                        error: None,
                        inline_included: include_inline,
                    });
                }
                Err(e) => items.push(CaptureManyItem {
                    camera: camera.clone(),
                    ok: false,
                    capture: None,
                    error: Some(ErrorInfo {
                        code: e.code().to_string(),
                        message: e.to_string(),
                    }),
                    inline_included: false,
                }),
            }
        }
        let mut result = ok_json(CaptureManyOutput { captures: items });
        for jpeg in images.into_iter().rev() {
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&jpeg),
                    "image/jpeg",
                ),
            );
        }
        result
    }

    #[tool(
        name = "capture_sequence",
        description = "Capture 2..=8 frames from one camera at interval_ms. The first frame opens/settles if needed; later frames reuse the warm session. Up to four inline JPEGs are attached.",
        input_schema = input_schema_arc::<Parameters<CaptureSequenceArgs>>(),
        output_schema = schema_arc::<CaptureSequenceOutput>()
    )]
    async fn capture_sequence(
        &self,
        Parameters(args): Parameters<CaptureSequenceArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let interval = args.effective_interval_ms();
        let start = std::time::Instant::now();
        let mut frames = Vec::with_capacity(args.frames as usize);
        let mut images = Vec::new();
        for index in 0..args.frames {
            if index > 0 && interval > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(interval)).await;
            }
            let include_inline = args.effective_inline() && index < 4;
            let one = CapturePhotoArgs {
                camera: args.camera.clone(),
                format: args.format.clone(),
                controls: args.controls.clone(),
                persist_controls: args.persist_controls,
                lock_exposure: Some(args.effective_lock_exposure()),
                settle_ms: Some(args.effective_settle_ms()),
                max_inline_width: Some(args.effective_max_inline_width()),
                save: Some(args.effective_save()),
                inline: Some(include_inline),
                region: args.region,
            };
            match self
                .capture_internal_suffixed(&one, "capture_sequence", Some(&format!("_f{index}")))
                .await
            {
                Ok(captured) => {
                    if include_inline {
                        images.push(captured.jpeg);
                    }
                    frames.push(SequenceFrame {
                        index,
                        capture: captured.out,
                        inline_included: include_inline,
                    });
                }
                Err(e) => return tool_error(&e),
            }
        }
        let camera = frames
            .first()
            .map(|f| f.capture.camera.clone())
            .unwrap_or(args.camera);
        let out = CaptureSequenceOutput {
            camera,
            frames,
            interval_ms: interval,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };
        let mut result = ok_json(out);
        for jpeg in images.into_iter().rev() {
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&jpeg),
                    "image/jpeg",
                ),
            );
        }
        result
    }

    #[tool(
        name = "capture_video",
        description = "Record a short MP4 (500..=30000 ms) with optional exposure lock. Returns the file path, a video/mp4 resource link, and up to four inline keyframes with luma/sharpness for models that cannot read video directly.",
        input_schema = input_schema_arc::<Parameters<CaptureVideoArgs>>(),
        output_schema = schema_arc::<CaptureVideoOutput>()
    )]
    async fn capture_video(
        &self,
        Parameters(args): Parameters<CaptureVideoArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
        let requested_duration = args.effective_duration_ms();
        let settle_ms = args.effective_settle_ms();
        let lock_exposure = args.effective_lock_exposure();
        let stem = format!(
            "{}_{}",
            summary.name,
            chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ")
        );
        let (tmp, final_path) = match self.captures.video_paths(&stem) {
            Ok(v) => v,
            Err(e) => return tool_error(&e),
        };
        let req = crate::backend::VideoRequest {
            path: tmp.clone(),
            duration: std::time::Duration::from_millis(requested_duration),
            settle: std::time::Duration::from_millis(settle_ms),
            lock_exposure,
        };
        let format = args.format.clone();
        let result = self
            .registry
            .capture_settling_with_format_state(
                &summary.name,
                format.clone(),
                move |session, _warm| {
                    if let Some(f) = &format {
                        if !session.format_satisfied(f)? {
                            session.set_format(f)?;
                        }
                    }
                    let rec = session.record_video(&req)?;
                    Ok((rec, false))
                },
            )
            .await;
        let rec = match result {
            Ok((rec, _)) => rec,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return tool_error(&e);
            }
        };
        let final_path = match self.captures.commit_video(&tmp, &final_path) {
            Ok(p) => p,
            Err(e) => return tool_error(&e),
        };
        let bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        let file_path = final_path.display().to_string();

        let mut frames = Vec::new();
        let mut jpegs = Vec::new();
        let mut frames_error = None;
        if args.effective_include_frames() {
            let times = evenly_spaced_times(rec.duration_ms, args.effective_frame_count());
            match self
                .extract_frames_from_file(
                    final_path.clone(),
                    times,
                    args.effective_max_inline_width(),
                    true,
                )
                .await
            {
                Ok((metadata, images)) => {
                    frames = metadata
                        .into_iter()
                        .map(|f| VideoFrame {
                            index: f.index,
                            timestamp_ms: f.timestamp_ms,
                            width: f.width,
                            height: f.height,
                            mean_luma: f.mean_luma,
                            sharpness: f.sharpness,
                            inline_width: f.inline_width,
                        })
                        .collect();
                    jpegs = images;
                }
                Err(e) => frames_error = Some(e.to_string()),
            }
        }

        let captured_at = chrono::Utc::now();
        self.audit.append(&CaptureAudit {
            timestamp: captured_at.to_rfc3339(),
            tool: "capture_video",
            camera: &summary.name,
            file_path: Some(&file_path),
            inline_width: frames.first().map(|f| f.inline_width).unwrap_or(0),
        });
        let out = CaptureVideoOutput {
            camera: summary.name,
            file_path: file_path.clone(),
            bytes,
            duration_ms: rec.duration_ms,
            requested_duration_ms: requested_duration,
            width: rec.width,
            height: rec.height,
            fps: rec.fps,
            warm: rec.warm,
            exposure_lock_requested: lock_exposure,
            exposure_locked: rec.exposure_locked,
            exposure_lock_reason: if lock_exposure {
                rec.exposure_lock_reason
            } else {
                Some("lock not requested".into())
            },
            frames,
            frames_error,
            timestamp: captured_at.to_rfc3339(),
            source: self.source.clone(),
        };
        let mut result = ok_json(out);
        for jpeg in jpegs.into_iter().rev() {
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&jpeg),
                    "image/jpeg",
                ),
            );
        }
        let name = final_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| file_path.clone());
        result.content.push(ContentBlock::ResourceLink(
            Resource::new(file_uri(&final_path), name)
                .with_mime_type("video/mp4")
                .with_size(bytes)
                .with_description("MP4 clip recorded by webcam-mcp"),
        ));
        result
    }

    #[tool(
        name = "wait_for_change",
        description = "Capture a baseline, then poll until the region's mean luma changes by threshold (0..1) or timeout_ms expires. Returns changed, score, samples, and before/after metadata + images.",
        input_schema = input_schema_arc::<Parameters<WaitForChangeArgs>>(),
        output_schema = schema_arc::<WaitForChangeOutput>()
    )]
    async fn wait_for_change(
        &self,
        Parameters(args): Parameters<WaitForChangeArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let base = CapturePhotoArgs {
            camera: args.camera.clone(),
            format: None,
            controls: None,
            persist_controls: false,
            lock_exposure: Some(args.effective_lock_exposure()),
            settle_ms: Some(args.effective_settle_ms()),
            max_inline_width: Some(args.effective_max_inline_width()),
            save: Some(false),
            inline: Some(args.effective_inline()),
            region: args.region,
        };
        let before = match self.capture_internal(&base, "wait_for_change").await {
            Ok(c) => c,
            Err(e) => return tool_error(&e),
        };
        let baseline = crate::imageio::signature(&before.frame, 32, 24);
        let threshold = args.effective_threshold();
        let timeout = std::time::Duration::from_millis(args.effective_timeout_ms());
        let interval = std::time::Duration::from_millis(args.effective_interval_ms());
        let start = std::time::Instant::now();
        let camera = before.out.camera.clone();
        let mut last_out = before.out.clone();
        let mut last_jpeg = before.jpeg.clone();
        let mut samples = 1u32;
        let mut score = 0.0f64;
        let mut changed = false;

        while start.elapsed() < timeout {
            let remaining = timeout.saturating_sub(start.elapsed());
            let sleep = interval.min(remaining);
            if sleep.is_zero() {
                break;
            }
            tokio::time::sleep(sleep).await;
            let next = match self.capture_internal(&base, "wait_for_change").await {
                Ok(c) => c,
                Err(e) => return tool_error(&e),
            };
            samples += 1;
            let sig = crate::imageio::signature(&next.frame, 32, 24);
            score = crate::imageio::signature_diff(&baseline, &sig);
            last_out = next.out;
            last_jpeg = next.jpeg;
            if score >= threshold {
                changed = true;
                break;
            }
        }

        let out = WaitForChangeOutput {
            camera,
            changed,
            score,
            threshold,
            elapsed_ms: start.elapsed().as_millis() as u64,
            samples,
            before: before.out,
            after: last_out,
        };
        let mut result = ok_json(out);
        if args.effective_inline() {
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&last_jpeg),
                    "image/jpeg",
                ),
            );
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&before.jpeg),
                    "image/jpeg",
                ),
            );
        }
        result
    }

    #[tool(
        name = "get_camera_settings",
        description = "Report a camera's active format and full control state, including persisted controls the camera no longer exposes. Opens the session if needed, which starts the camera stream (and its LED).",
        output_schema = schema_arc::<GetCameraSettingsOutput>()
    )]
    async fn get_camera_settings(
        &self,
        Parameters(args): Parameters<GetCameraSettingsArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
        let (active_format, controls) = match self.registry.settings(&summary.name).await {
            Ok(v) => v,
            Err(e) => return tool_error(&e),
        };
        // `settings` opens the session, so the pre-call status can be stale.
        let status = self
            .registry
            .resolve(&args.camera)
            .await
            .map(|s| s.status)
            .unwrap_or(summary.status);
        let profile_persisted = self.registry.profile_controls(&summary.name).await;
        // Open-time rejections carry the real backend reason; keep them ahead
        // of the generic "not exposed" entries and avoid duplicates.
        let mut unsupported: Vec<UnsupportedControl> = self
            .registry
            .take_apply_errors(&summary.name)
            .into_iter()
            .map(|e| UnsupportedControl {
                requested_id: e.id,
                reason: format!("{}: {}", e.code, e.message),
            })
            .collect();
        for id in profile_persisted
            .keys()
            .filter(|id| !controls.iter().any(|c| &c.id == *id))
        {
            if !unsupported.iter().any(|u| &u.requested_id == id) {
                unsupported.push(UnsupportedControl {
                    requested_id: id.clone(),
                    reason: Error::NotSupportedByCamera {
                        control: id.clone(),
                        reason: "not exposed by this camera".into(),
                    }
                    .code()
                    .to_string(),
                });
            }
        }
        ok_json(GetCameraSettingsOutput {
            name: summary.name,
            status,
            active_format,
            controls,
            unsupported,
            profile_persisted,
        })
    }

    #[tool(
        name = "set_camera_settings",
        description = "Apply camera controls; rejected controls are reported honestly with stable error codes, applied values can be persisted to the profile.",
        input_schema = input_schema_arc::<Parameters<SetCameraSettingsArgs>>(),
        output_schema = schema_arc::<SetCameraSettingsOutput>()
    )]
    async fn set_camera_settings(
        &self,
        Parameters(args): Parameters<SetCameraSettingsArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
        let controls: Vec<(String, crate::backend::ControlValue)> =
            args.controls.into_iter().collect();
        match self
            .registry
            .set_settings(&summary.name, controls, args.persist)
            .await
        {
            Ok(mut outcome) => {
                outcome
                    .rejected
                    .extend(self.registry.take_apply_errors(&summary.name));
                ok_json(SetCameraSettingsOutput {
                    applied: outcome.applied,
                    rejected: outcome.rejected,
                })
            }
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "set_camera_label",
        description = "Set or clear a semantic camera label (e.g. 'door', 'desk') stored in the profile and returned by list_cameras. Labels are accepted as camera references when unambiguous.",
        output_schema = schema_arc::<SetCameraLabelOutput>()
    )]
    async fn set_camera_label(
        &self,
        Parameters(args): Parameters<SetCameraLabelArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        match self.registry.set_label(&args.camera, args.label).await {
            Ok(label) => {
                let name = self
                    .registry
                    .resolve(&args.camera)
                    .await
                    .map(|s| s.name)
                    .unwrap_or(args.camera);
                ok_json(SetCameraLabelOutput { name, label })
            }
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "extract_video_frames",
        description = "Decode up to four frames from a saved MP4 at explicit timestamps or evenly spaced positions. Returns inline JPEGs plus luma/sharpness so a non-video model can inspect a clip.",
        input_schema = input_schema_arc::<Parameters<ExtractFramesArgs>>(),
        output_schema = schema_arc::<ExtractFramesOutput>()
    )]
    async fn extract_video_frames(
        &self,
        Parameters(args): Parameters<ExtractFramesArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        let path = match self.captures.path_for(&args.name) {
            Ok(p) => p,
            Err(e) => return tool_error(&e),
        };
        let info = match self.probe_video_file(path.clone()).await {
            Ok(i) => i,
            Err(e) => return tool_error(&e),
        };
        let times = args
            .times_ms
            .clone()
            .unwrap_or_else(|| evenly_spaced_times(info.duration_ms, args.effective_count()));
        let (frames, jpegs) = match self
            .extract_frames_from_file(
                path,
                times,
                args.effective_max_inline_width(),
                args.effective_inline(),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return tool_error(&e),
        };
        let out = ExtractFramesOutput {
            name: args.name,
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            fps: info.fps,
            frames,
        };
        let mut result = ok_json(out);
        for jpeg in jpegs.into_iter().rev() {
            result.content.insert(
                0,
                ContentBlock::image(
                    base64::engine::general_purpose::STANDARD.encode(&jpeg),
                    "image/jpeg",
                ),
            );
        }
        result
    }

    #[tool(
        name = "video_info",
        description = "Read duration, dimensions, frame rate, and file size for a saved MP4.",
        output_schema = schema_arc::<VideoInfoOutput>()
    )]
    async fn video_info(&self, Parameters(args): Parameters<VideoInfoArgs>) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        let path = match self.captures.path_for(&args.name) {
            Ok(p) => p,
            Err(e) => return tool_error(&e),
        };
        let info = match self.probe_video_file(path.clone()).await {
            Ok(i) => i,
            Err(e) => return tool_error(&e),
        };
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        ok_json(VideoInfoOutput {
            name: args.name,
            bytes,
            duration_ms: info.duration_ms,
            width: info.width,
            height: info.height,
            fps: info.fps,
        })
    }

    #[tool(
        name = "list_captures",
        description = "List saved PNG/MP4 media newest first, with kind, size, and modification time. Never lists symlinks, partial recordings, or files outside the captures directory.",
        output_schema = schema_arc::<ListCapturesOutput>()
    )]
    async fn list_captures(
        &self,
        Parameters(args): Parameters<ListCapturesArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        match self.captures.list(args.effective_limit()) {
            Ok((captures, total)) => ok_json(ListCapturesOutput {
                truncated: total > captures.len(),
                captures,
                total,
            }),
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "delete_capture",
        description = "Delete one saved PNG/MP4 by file name (from list_captures). Paths, symlinks, and other extensions are rejected.",
        output_schema = schema_arc::<DeleteCaptureOutput>()
    )]
    async fn delete_capture(
        &self,
        Parameters(args): Parameters<DeleteCaptureArgs>,
    ) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        match self.captures.delete(&args.name) {
            Ok(deleted) => ok_json(DeleteCaptureOutput {
                name: args.name,
                deleted,
            }),
            Err(e) => tool_error(&e),
        }
    }

    #[tool(
        name = "close_camera",
        description = "Close a camera's warm session (idempotent).",
        output_schema = schema_arc::<CloseCameraOutput>()
    )]
    async fn close_camera(&self, Parameters(args): Parameters<CloseCameraArgs>) -> CallToolResult {
        if let Err(e) = args.validate() {
            return tool_error(&e);
        }
        if let Err(e) = self.ensure_ready().await {
            return tool_error(&e);
        }
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
        match self.registry.close(&summary.name).await {
            Ok((closed, was_warm)) => ok_json(CloseCameraOutput {
                name: summary.name,
                closed,
                was_warm,
            }),
            Err(e) => tool_error(&e),
        }
    }
}

#[tool_handler(
    name = "webcam-mcp",
    instructions = "Webcam capture for agents: stable multi-camera identity, semantic labels, warm sessions, honest control reporting, inline images with luma/sharpness metrics. Cold captures settle ~5.5 s; warm captures are fast — pre-warm with open_camera. Use capture_many for batches, capture_sequence for a burst, wait_for_change for motion/lighting, capture_video for an MP4 clip (inline keyframes plus a file:// link for video-capable clients), extract_video_frames/video_info to read a saved clip, and list_captures for saved files."
)]
impl ServerHandler for WebcamServer {}

/// Serve over stdio until the peer disconnects. stdout is the MCP channel.
pub async fn serve_stdio(
    registry: Arc<Registry>,
    captures: Arc<CaptureDir>,
    audit: Arc<AuditLog>,
    settle: SettleConfig,
    source: impl Into<String>,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let server = WebcamServer::new(registry, captures, audit, settle, source);
    let service = server.serve(rmcp::transport::io::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::backend::ControlValue;
    use crate::registry::RegistryConfig;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("webcam-mcp-server-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    async fn server(tag: &str) -> (WebcamServer, Arc<MockBackend>) {
        let backend = Arc::new(MockBackend::new());
        let dir = temp_dir(tag);
        let registry = Arc::new(Registry::new(
            backend.clone(),
            RegistryConfig::with_config_dir(dir.clone()),
        ));
        registry.refresh().await.unwrap();
        let captures = Arc::new(CaptureDir::new(dir.join("captures")).unwrap());
        let audit = Arc::new(AuditLog::new(dir));
        let settle = SettleConfig {
            settle_ms: 50,
            lock_delay_ms: 0,
            ..Default::default()
        };
        (
            WebcamServer::new(registry, captures, audit, settle, "mock"),
            backend,
        )
    }

    fn capture_args(camera: &str) -> CapturePhotoArgs {
        CapturePhotoArgs {
            camera: camera.into(),
            format: None,
            controls: None,
            persist_controls: false,
            lock_exposure: None,
            settle_ms: Some(50),
            max_inline_width: Some(64),
            save: Some(true),
            inline: None,
            region: None,
        }
    }

    #[test]
    fn tool_router_lists_all_tools_with_output_schemas() {
        let router = WebcamServer::tool_router();
        let tools = router.list_all();
        let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names.len(), 15, "unexpected tool count: {names:?}");
        for expected in [
            "list_cameras",
            "open_camera",
            "capture_photo",
            "capture_many",
            "capture_sequence",
            "capture_video",
            "extract_video_frames",
            "video_info",
            "wait_for_change",
            "get_camera_settings",
            "set_camera_settings",
            "set_camera_label",
            "list_captures",
            "delete_capture",
            "close_camera",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing tool {expected}: {names:?}"
            );
        }
        for t in &tools {
            assert!(
                t.output_schema.is_some(),
                "tool {} lacks outputSchema",
                t.name
            );
        }
        let capture = tools.iter().find(|t| t.name == "capture_photo").unwrap();
        let schema = serde_json::to_value(&capture.input_schema).unwrap();
        let props = schema.get("properties").unwrap();
        assert!(props.get("camera").is_some());
        assert!(props.get("dir").is_none());
    }

    #[tokio::test]
    async fn list_cameras_reports_capability_probe_failure() {
        let mut backend = MockBackend::new();
        backend.fail_capabilities_with = Some(Error::Backend("probe failed".into()));
        let backend = Arc::new(backend);
        let dir = temp_dir("cap-fail");
        let registry = Arc::new(Registry::new(
            backend,
            RegistryConfig::with_config_dir(dir.clone()),
        ));
        registry.refresh().await.unwrap();
        let captures = Arc::new(CaptureDir::new(dir.join("captures")).unwrap());
        let audit = Arc::new(AuditLog::new(dir));
        let server = WebcamServer::new(registry, captures, audit, SettleConfig::default(), "mock");

        let result = server.list_cameras(Parameters(ListCamerasArgs {})).await;
        let structured = result.structured_content.expect("structuredContent");
        let s600 = structured["cameras"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "emeet-smartcam-s600")
            .expect("S600 listed");
        assert!(s600["formats_top"].as_array().unwrap().is_empty());
        assert!(
            s600["capabilities_error"]
                .as_str()
                .unwrap()
                .contains("probe failed"),
            "capability failure must be visible: {s600}"
        );
    }

    #[tokio::test]
    async fn open_camera_reports_persisted_control_rejections() {
        let (server, backend) = server("open-errors").await;
        let mut controls = BTreeMap::new();
        controls.insert("brightness".to_string(), ControlValue::Int(60));
        let set = server
            .set_camera_settings(Parameters(SetCameraSettingsArgs {
                camera: "s600".into(),
                controls,
                persist: true,
            }))
            .await;
        assert_eq!(set.is_error, Some(false));
        server
            .close_camera(Parameters(CloseCameraArgs {
                camera: "s600".into(),
            }))
            .await;

        *backend.reject_control_on_open.lock().unwrap() = Some("brightness".into());
        let open = server
            .open_camera(Parameters(OpenCameraArgs {
                camera: "s600".into(),
                format: None,
                settle_ms: Some(0),
            }))
            .await;
        let sc = open.structured_content.expect("structuredContent");
        let errors = sc["apply_errors"].as_array().expect("apply_errors");
        assert_eq!(errors.len(), 1, "expected one open rejection: {sc}");
        assert_eq!(errors[0]["id"], "brightness");
        assert!(
            errors[0]["message"]
                .as_str()
                .unwrap()
                .contains("injected open rejection"),
            "the real reason must be reported: {sc}"
        );
    }

    #[tokio::test]
    async fn capture_photo_returns_image_and_structured_content() {
        let (server, _) = server("capture").await;
        let result = server.capture_photo(Parameters(capture_args("s600"))).await;
        assert_eq!(result.is_error, Some(false));
        assert!(
            matches!(result.content.first(), Some(ContentBlock::Image(_))),
            "first content block must be the inline image"
        );
        let structured = result.structured_content.expect("structuredContent");
        assert_eq!(structured["camera"], "emeet-smartcam-s600");
        assert_eq!(structured["actual_width"], 64);
        assert_eq!(structured["fourcc"], "YUY2");
        let path = structured["file_path"].as_str().expect("file_path");
        assert!(path.ends_with(".png"));
        assert!(std::path::Path::new(path).exists());
        assert_eq!(structured["saved"], true);
    }

    #[tokio::test]
    async fn capture_video_saves_mp4_and_links_it() {
        let (server, _) = server("video").await;
        let result = server
            .capture_video(Parameters(CaptureVideoArgs {
                camera: "s600".into(),
                duration_ms: Some(700),
                format: None,
                settle_ms: Some(0),
                lock_exposure: Some(false),
                include_frames: Some(false),
                frame_count: None,
                max_inline_width: None,
            }))
            .await;
        assert_eq!(result.is_error, Some(false));
        let sc = result
            .structured_content
            .clone()
            .expect("structuredContent");
        assert_eq!(sc["camera"], "emeet-smartcam-s600");
        assert_eq!(sc["requested_duration_ms"], 700);
        assert_eq!(sc["duration_ms"], 700);
        assert_eq!(sc["width"], 64);
        assert_eq!(sc["height"], 48);
        assert_eq!(sc["exposure_locked"], false);
        assert_eq!(sc["exposure_lock_reason"], "lock not requested");
        let path = sc["file_path"].as_str().expect("file_path");
        assert!(path.ends_with(".mp4"));
        assert!(std::path::Path::new(path).exists());
        assert!(sc["frames"].as_array().unwrap().is_empty());
        assert!(
            matches!(result.content.last(), Some(ContentBlock::ResourceLink(_))),
            "video-capable clients need a file link: {:?}",
            result.content
        );
    }

    #[tokio::test]
    async fn video_tools_reject_bad_input() {
        let (server, _) = server("video-invalid").await;

        let too_short = server
            .capture_video(Parameters(CaptureVideoArgs {
                camera: "s600".into(),
                duration_ms: Some(100),
                format: None,
                settle_ms: None,
                lock_exposure: None,
                include_frames: None,
                frame_count: None,
                max_inline_width: None,
            }))
            .await;
        assert_eq!(too_short.is_error, Some(true));

        let too_many_frames = server
            .capture_video(Parameters(CaptureVideoArgs {
                camera: "s600".into(),
                duration_ms: None,
                format: None,
                settle_ms: None,
                lock_exposure: None,
                include_frames: None,
                frame_count: Some(5),
                max_inline_width: None,
            }))
            .await;
        assert_eq!(too_many_frames.is_error, Some(true));

        for (name, times) in [
            ("clip.png", None),
            ("../clip.mp4", None),
            ("clip.mp4", Some(vec![0, 100, 200, 300, 400])),
        ] {
            let result = server
                .extract_video_frames(Parameters(ExtractFramesArgs {
                    name: name.into(),
                    times_ms: times,
                    count: None,
                    max_inline_width: None,
                    inline: None,
                }))
                .await;
            assert_eq!(result.is_error, Some(true), "{name} should be rejected");
        }

        let info = server
            .video_info(Parameters(VideoInfoArgs {
                name: "../clip.mp4".into(),
            }))
            .await;
        assert_eq!(info.is_error, Some(true));
    }

    #[tokio::test]
    async fn delete_capture_removes_a_saved_video() {
        let (server, _) = server("video-delete").await;
        let captured = server
            .capture_video(Parameters(CaptureVideoArgs {
                camera: "s600".into(),
                duration_ms: Some(600),
                format: None,
                settle_ms: Some(0),
                lock_exposure: Some(false),
                include_frames: Some(false),
                frame_count: None,
                max_inline_width: None,
            }))
            .await;
        let sc = captured.structured_content.expect("structuredContent");
        let name = std::path::Path::new(sc["file_path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let listed = server
            .list_captures(Parameters(ListCapturesArgs::default()))
            .await;
        let sc = listed.structured_content.expect("structuredContent");
        assert_eq!(sc["total"], 1, "{sc}");
        assert_eq!(sc["captures"][0]["kind"], "video");

        let deleted = server
            .delete_capture(Parameters(DeleteCaptureArgs { name }))
            .await;
        assert_eq!(deleted.is_error, Some(false));
        let after = server
            .list_captures(Parameters(ListCapturesArgs::default()))
            .await;
        assert_eq!(
            after.structured_content.expect("structuredContent")["total"],
            0
        );
    }

    #[tokio::test]
    async fn capture_photo_region_and_metrics() {
        let (server, _) = server("region").await;
        let mut args = capture_args("s600");
        args.region = Some(crate::imageio::Region {
            x: 8,
            y: 8,
            width: 16,
            height: 16,
        });
        let result = server.capture_photo(Parameters(args)).await;
        let structured = result.structured_content.expect("structuredContent");
        assert_eq!(structured["actual_width"], 64);
        assert_eq!(structured["output_width"], 16);
        assert_eq!(structured["output_height"], 16);
        assert_eq!(structured["region"]["x"], 8);
        assert!(structured["mean_luma"].as_f64().unwrap() >= 0.0);
        assert!(structured["sharpness"].as_f64().unwrap() >= 0.0);
    }

    #[tokio::test]
    async fn capture_many_returns_per_camera_items_and_images() {
        let (server, _) = server("many").await;
        let result = server
            .capture_many(Parameters(CaptureManyArgs {
                cameras: vec!["s600".into(), "macbook-pro-camera".into()],
                format: None,
                controls: None,
                persist_controls: false,
                lock_exposure: Some(false),
                settle_ms: Some(50),
                max_inline_width: Some(64),
                save: Some(false),
                inline: Some(true),
                region: None,
            }))
            .await;
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.expect("structuredContent");
        let items = structured["captures"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i["ok"] == true));
        let images = result
            .content
            .iter()
            .filter(|c| matches!(c, ContentBlock::Image(_)))
            .count();
        assert_eq!(images, 2);
        assert!(items[0]["capture"]["mean_luma"].is_number());
    }

    #[tokio::test]
    async fn capture_many_reports_per_camera_errors() {
        let (server, _) = server("many-err").await;
        let result = server
            .capture_many(Parameters(CaptureManyArgs {
                cameras: vec!["s600".into(), "does-not-exist".into()],
                format: None,
                controls: None,
                persist_controls: false,
                lock_exposure: Some(false),
                settle_ms: Some(50),
                max_inline_width: Some(64),
                save: Some(false),
                inline: Some(false),
                region: None,
            }))
            .await;
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.expect("structuredContent");
        let items = structured["captures"].as_array().unwrap();
        assert_eq!(items[0]["ok"], true);
        assert_eq!(items[1]["ok"], false);
        assert_eq!(items[1]["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn capture_sequence_returns_frames_and_images() {
        let (server, _) = server("sequence").await;
        let result = server
            .capture_sequence(Parameters(CaptureSequenceArgs {
                camera: "s600".into(),
                frames: 3,
                interval_ms: Some(0),
                format: None,
                controls: None,
                persist_controls: false,
                lock_exposure: Some(false),
                settle_ms: Some(50),
                max_inline_width: Some(64),
                save: Some(false),
                inline: Some(true),
                region: None,
            }))
            .await;
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.expect("structuredContent");
        let frames = structured["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["index"], 0);
        assert_eq!(frames[2]["index"], 2);
        assert!(frames.iter().all(|f| f["inline_included"] == true));
        assert_eq!(
            result
                .content
                .iter()
                .filter(|c| matches!(c, ContentBlock::Image(_)))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn wait_for_change_times_out_on_a_static_scene() {
        let (server, _) = server("wait").await;
        let result = server
            .wait_for_change(Parameters(WaitForChangeArgs {
                camera: "s600".into(),
                region: None,
                timeout_ms: Some(100),
                interval_ms: Some(100),
                threshold: Some(0.5),
                max_inline_width: Some(64),
                inline: Some(true),
                settle_ms: Some(50),
                lock_exposure: Some(false),
            }))
            .await;
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.expect("structuredContent");
        assert_eq!(structured["changed"], false);
        assert_eq!(structured["score"], 0.0);
        assert!(structured["samples"].as_u64().unwrap() >= 2);
        assert_eq!(
            result
                .content
                .iter()
                .filter(|c| matches!(c, ContentBlock::Image(_)))
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn label_roundtrip_appears_in_list_cameras() {
        let (server, _) = server("label").await;
        let set = server
            .set_camera_label(Parameters(SetCameraLabelArgs {
                camera: "s600".into(),
                label: Some("door".into()),
            }))
            .await;
        let structured = set.structured_content.expect("structuredContent");
        assert_eq!(structured["label"], "door");

        let list = server.list_cameras(Parameters(ListCamerasArgs {})).await;
        let structured = list.structured_content.expect("structuredContent");
        let s600 = structured["cameras"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "emeet-smartcam-s600")
            .unwrap();
        assert_eq!(s600["label"], "door");

        let _ = server
            .set_camera_label(Parameters(SetCameraLabelArgs {
                camera: "s600".into(),
                label: None,
            }))
            .await;
        let list = server.list_cameras(Parameters(ListCamerasArgs {})).await;
        let structured = list.structured_content.expect("structuredContent");
        let s600 = structured["cameras"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "emeet-smartcam-s600")
            .unwrap();
        assert!(s600["label"].is_null());
    }

    #[tokio::test]
    async fn list_and_delete_captures() {
        let (server, _) = server("captures").await;
        let captured = server.capture_photo(Parameters(capture_args("s600"))).await;
        let structured = captured.structured_content.expect("structuredContent");
        let name = std::path::Path::new(structured["file_path"].as_str().unwrap())
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let list = server
            .list_captures(Parameters(ListCapturesArgs { limit: None }))
            .await;
        let structured = list.structured_content.expect("structuredContent");
        assert_eq!(structured["total"], 1);
        assert_eq!(structured["captures"][0]["name"], name);

        let deleted = server
            .delete_capture(Parameters(DeleteCaptureArgs { name: name.clone() }))
            .await;
        let structured = deleted.structured_content.expect("structuredContent");
        assert_eq!(structured["deleted"], true);

        let list = server
            .list_captures(Parameters(ListCapturesArgs { limit: None }))
            .await;
        let structured = list.structured_content.expect("structuredContent");
        assert_eq!(structured["total"], 0);
    }

    #[tokio::test]
    async fn capture_photo_inline_false_returns_metadata_only_and_audits() {
        let (server, _) = server("capture-no-inline").await;
        let mut args = capture_args("s600");
        args.inline = Some(false);
        args.save = Some(false);
        let result = server.capture_photo(Parameters(args)).await;
        assert_eq!(result.is_error, Some(false));
        assert!(
            result
                .content
                .iter()
                .all(|c| !matches!(c, ContentBlock::Image(_))),
            "inline:false must not return an image block"
        );
        let structured = result.structured_content.expect("structuredContent");
        assert_eq!(structured["saved"], false);
        assert!(structured["file_path"].is_null());
        assert_eq!(structured["inline_width"], 0);

        let audit = std::fs::read_to_string(server.audit.path()).expect("audit log");
        let line: serde_json::Value = serde_json::from_str(audit.lines().next().unwrap()).unwrap();
        assert_eq!(line["tool"], "capture_photo");
        assert_eq!(line["camera"], "emeet-smartcam-s600");
        assert_eq!(line["inline_width"], 0);
        assert!(line.get("file_path").is_none(), "no file was written");
    }

    #[tokio::test]
    async fn capture_photo_unknown_camera_is_structured_error() {
        let (server, _) = server("capture-err").await;
        let result = server
            .capture_photo(Parameters(capture_args("does-not-exist")))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(
            result.structured_content.is_none(),
            "an error must not carry success-schema structuredContent"
        );
        let text = match result.content.first() {
            Some(ContentBlock::Text(t)) => t.text.clone(),
            other => panic!("expected a text error block, got {other:?}"),
        };
        let payload: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(payload["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn list_cameras_includes_formats_and_controls() {
        let (server, _) = server("list").await;
        let result = server.list_cameras(Parameters(ListCamerasArgs {})).await;
        let structured = result.structured_content.expect("structuredContent");
        let cams = structured["cameras"].as_array().unwrap();
        assert_eq!(cams.len(), 2);
        let s600 = cams
            .iter()
            .find(|c| c["name"] == "emeet-smartcam-s600")
            .unwrap();
        assert!(!s600["formats_top"].as_array().unwrap().is_empty());
        assert!(s600["controls_supported"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "brightness"));
    }

    #[tokio::test]
    async fn set_settings_reports_applied_and_rejected() {
        let (server, _) = server("set").await;
        let mut controls = BTreeMap::new();
        controls.insert("brightness".to_string(), ControlValue::Int(70));
        controls.insert("bogus".to_string(), ControlValue::Bool(true));
        let result = server
            .set_camera_settings(Parameters(SetCameraSettingsArgs {
                camera: "s600".into(),
                controls,
                persist: false,
            }))
            .await;
        let structured = result.structured_content.expect("structuredContent");
        assert_eq!(structured["applied"][0]["id"], "brightness");
        assert_eq!(structured["rejected"][0]["id"], "bogus");
        assert_eq!(structured["rejected"][0]["code"], "not_supported_by_camera");
    }

    #[tokio::test]
    async fn open_then_capture_is_warm() {
        let (server, _) = server("warm").await;
        let open = server
            .open_camera(Parameters(OpenCameraArgs {
                camera: "s600".into(),
                format: None,
                settle_ms: Some(50),
            }))
            .await;
        let open_structured = open.structured_content.expect("structuredContent");
        assert_eq!(open_structured["warm"], false);
        let capture = server.capture_photo(Parameters(capture_args("s600"))).await;
        let structured = capture.structured_content.expect("structuredContent");
        assert_eq!(structured["warm"], true);
        assert!(structured["settle_ms_used"].as_u64().unwrap() < 500);
    }

    #[tokio::test]
    async fn settings_read_does_not_make_the_next_capture_warm() {
        let (server, _) = server("settings-cold").await;
        // A settings read opens the stream but does not converge it.
        let _ = server
            .get_camera_settings(Parameters(GetCameraSettingsArgs {
                camera: "s600".into(),
            }))
            .await;
        let capture = server.capture_photo(Parameters(capture_args("s600"))).await;
        let structured = capture.structured_content.expect("structuredContent");
        assert_eq!(
            structured["warm"], false,
            "an unsettled session must not take the warm path"
        );
        assert!(structured["settle_ms_used"].as_u64().unwrap() >= 50);
    }

    #[tokio::test]
    async fn settle_affecting_setting_invalidates_warmth() {
        let (server, _) = server("settings-unsettle").await;
        let open = server
            .open_camera(Parameters(OpenCameraArgs {
                camera: "s600".into(),
                format: None,
                settle_ms: Some(50),
            }))
            .await;
        assert_eq!(open.structured_content.unwrap()["warm"], false);

        let mut controls = BTreeMap::new();
        controls.insert("focus_auto".to_string(), ControlValue::Bool(false));
        let set = server
            .set_camera_settings(Parameters(SetCameraSettingsArgs {
                camera: "s600".into(),
                controls,
                persist: false,
            }))
            .await;
        assert_eq!(set.is_error, Some(false));

        let capture = server.capture_photo(Parameters(capture_args("s600"))).await;
        let structured = capture.structured_content.expect("structuredContent");
        assert_eq!(
            structured["warm"], false,
            "a focus change must force a re-settle"
        );
    }

    #[tokio::test]
    async fn resending_the_current_focus_value_stays_warm() {
        let (server, _) = server("settings-same").await;
        let open = server
            .open_camera(Parameters(OpenCameraArgs {
                camera: "s600".into(),
                format: None,
                settle_ms: Some(50),
            }))
            .await;
        assert_eq!(open.structured_content.unwrap()["warm"], false);

        let mut controls = BTreeMap::new();
        controls.insert("focus_auto".to_string(), ControlValue::Bool(true)); // mock default
        let set = server
            .set_camera_settings(Parameters(SetCameraSettingsArgs {
                camera: "s600".into(),
                controls,
                persist: false,
            }))
            .await;
        assert_eq!(set.is_error, Some(false));

        let capture = server.capture_photo(Parameters(capture_args("s600"))).await;
        let structured = capture.structured_content.expect("structuredContent");
        assert_eq!(
            structured["warm"], true,
            "an unchanged focus value must not invalidate the session"
        );
    }

    #[test]
    fn controls_cap_is_declared_in_input_schemas() {
        let router = WebcamServer::tool_router();
        let tools = router.list_all();
        for name in ["capture_photo", "set_camera_settings"] {
            let tool = tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name}"));
            let schema = serde_json::to_value(&tool.input_schema).unwrap();
            let controls = schema
                .pointer("/properties/controls")
                .unwrap_or_else(|| panic!("{name} lacks a controls property: {schema}"));
            assert_eq!(
                controls.get("maxProperties").and_then(|v| v.as_u64()),
                Some(crate::tools::schema::CONTROLS_MAX as u64),
                "{name} does not declare the controls cap: {schema}"
            );
        }
    }
}
