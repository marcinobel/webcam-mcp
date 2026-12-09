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
use crate::backend::Error;
use crate::imageio::CaptureDir;
use crate::pipeline::{self, CaptureRequest, SettleConfig};
use crate::registry::{CameraStatus, Registry};
use crate::tools::schema::{
    CameraInfo, CapturePhotoArgs, CapturePhotoOutput, CloseCameraArgs, CloseCameraOutput,
    GetCameraSettingsArgs, GetCameraSettingsOutput, ListCamerasArgs, ListCamerasOutput,
    OpenCameraArgs, OpenCameraOutput, RejectedControl, SetCameraSettingsArgs,
    SetCameraSettingsOutput, UnsupportedControl,
};
use base64::Engine;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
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

fn tool_error(e: &Error) -> CallToolResult {
    let payload = serde_json::json!({
        "error": { "code": e.code(), "message": e.to_string() }
    });
    CallToolResult::error(vec![ContentBlock::text(payload.to_string())])
}

#[tool_router]
impl WebcamServer {
    #[tool(
        name = "list_cameras",
        description = "List cameras known to the server: registry name, identity, status, top formats (pixel-count desc, cap 8), and exposed control ids.",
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
        let mut cameras = Vec::with_capacity(summaries.len());
        for s in summaries {
            let (formats_top, controls_supported, capabilities_error) = if s.status
                == CameraStatus::Offline
            {
                (Vec::new(), Vec::new(), None)
            } else {
                match self.registry.capabilities(&s.name).await {
                    Ok(caps) => {
                        let mut formats = caps.formats.clone();
                        formats
                            .sort_by_key(|f| std::cmp::Reverse(f.width as u64 * f.height as u64));
                        formats.truncate(8);
                        let controls = caps.controls.iter().map(|c| c.id.clone()).collect();
                        (formats, controls, None)
                    }
                    Err(e) => {
                        tracing::warn!(camera = %s.name, error = %e, "capabilities probe failed");
                        (Vec::new(), Vec::new(), Some(e.to_string()))
                    }
                }
            };
            let notes = if s.unique_string.is_none() {
                Some("no unique id reported; identity bound by name + last index".into())
            } else {
                None
            };
            cameras.push(CameraInfo {
                name: s.name,
                human_name: s.human_name,
                backend: s.backend,
                unique_string: s.unique_string,
                index: s.index,
                status: s.status,
                formats_top,
                controls_supported,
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
        description = "Capture one still: optional format/control overrides, settle + exposure lock, inline JPEG plus full-resolution PNG and quality metadata.",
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
        let summary = match self.registry.resolve(&args.camera).await {
            Ok(s) => s,
            Err(e) => return tool_error(&e),
        };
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

        let outcome = match self
            .registry
            .capture_settling_with_format(
                &summary.name,
                args.format.clone(),
                move |session, warm| pipeline::run_capture(session, warm, &req, &settle),
            )
            .await
        {
            Ok((o, _)) => o,
            Err(e) => return tool_error(&e),
        };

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

        // Stamp the capture time before encoding (which can take hundreds of ms).
        let captured_at = chrono::Utc::now();
        let frame_age_ms = outcome.frame.timestamp.map(|ts| {
            std::time::Instant::now()
                .saturating_duration_since(ts)
                .as_millis() as u64
        });
        // Encode outside the registry lock and off the reactor: a 4K JPEG/PNG
        // encode blocks for hundreds of milliseconds (plan §5).
        let frame = outcome.frame;
        let captures = self.captures.clone();
        let name = summary.name.clone();
        let encoded = tokio::task::spawn_blocking(move || {
            let (jpeg, inline_width) = if inline {
                crate::imageio::encode_jpeg_inline(&frame, max_inline)?
            } else {
                (Vec::new(), 0)
            };
            let file_path = if save {
                let stem = format!(
                    "{}_{}",
                    name,
                    chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ")
                );
                Some(captures.write_png(&frame, &stem)?.display().to_string())
            } else {
                None
            };
            Ok::<_, Error>((jpeg, inline_width, file_path))
        })
        .await;
        let (jpeg, inline_width, file_path) = match encoded {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return tool_error(&e),
            Err(e) => return tool_error(&Error::Backend(format!("encode task panicked: {e}"))),
        };

        let apply_errors = self.registry.take_apply_errors(&summary.name);
        self.audit.append(&CaptureAudit {
            timestamp: captured_at.to_rfc3339(),
            tool: "capture_photo",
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
            fourcc: outcome.actual_format.fourcc.clone(),
            fps: outcome.actual_format.fps,
            fps_estimated: outcome.actual_format.fps_estimated,
            settle_ms_used: outcome.settle_ms_used,
            frame_age_ms,
            warm: outcome.warm,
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
        let mut result = ok_json(out);
        // Image first so the model sees it before the metadata block.
        if inline {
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
    instructions = "Webcam capture for agents: stable multi-camera identity, warm sessions, honest control reporting. Cold captures settle ~5.5 s; warm captures are fast — pre-warm with open_camera."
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
        }
    }

    #[test]
    fn tool_router_lists_six_tools_with_output_schemas() {
        let router = WebcamServer::tool_router();
        let tools = router.list_all();
        let names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
        for expected in [
            "list_cameras",
            "open_camera",
            "capture_photo",
            "get_camera_settings",
            "set_camera_settings",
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
