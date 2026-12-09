//! CLI entry point (plan §3, §6 CLI subcommands).
//!
//! `serve` (default) runs the stdio MCP server; `cameras`, `capture`,
//! `controls`, `set` are shell/debug entry points sharing the same registry and
//! pipeline. stdout is the MCP stdio channel in `serve`: logs go to stderr only.

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use webcam_mcp::audit::AuditLog;
use webcam_mcp::backend::nokhwa::NokhwaBackend;
use webcam_mcp::backend::{ControlValue, FormatRequest, ValueType};
use webcam_mcp::config_lock::ConfigLock;
use webcam_mcp::imageio::CaptureDir;
use webcam_mcp::pipeline::{self, CaptureRequest, SettleConfig};
use webcam_mcp::registry::{Registry, RegistryConfig};
use webcam_mcp::server;

#[derive(Parser)]
#[command(
    name = "webcam-mcp",
    version,
    about = "MCP server for USB and built-in webcams: stable identity, warm sessions, settle pipeline"
)]
struct Cli {
    /// Config directory (profiles.json + captures). Defaults to the platform
    /// config dir for webcam-mcp.
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server over stdio (default)
    Serve,
    /// List cameras with identity, top formats, and controls
    Cameras,
    /// Capture one still to a PNG file
    Capture {
        /// Registry name, unique id, or name substring
        camera: String,
        /// Requested format, e.g. 1920x1080 or 1920x1080@30
        #[arg(long)]
        format: Option<String>,
        /// Output path (default: <config>/captures/<camera>_<timestamp>.png)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Skip locking exposure after convergence (stills lock by default)
        #[arg(long)]
        no_lock_exposure: bool,
        /// Convergence discard time in ms (cold path)
        #[arg(long, default_value_t = 4500)]
        settle: u64,
    },
    /// Show a camera's active format and control state
    Controls { camera: String },
    /// Apply controls, e.g. `set s600 focus_auto=1 brightness=70`
    Set {
        camera: String,
        /// Assignments in id=value form
        assignments: Vec<String>,
        /// Persist applied values to profiles.json
        #[arg(long)]
        persist: bool,
    },
}

fn default_config_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "webcam-mcp")
        .map(|p| p.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".webcam-mcp"))
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// AVFoundation delivers capture-session teardown to the main run loop, and a
/// stdio server never runs one by itself: every closed session (with its CMIO
/// graph) would stay alive. The `#[tokio::main]` root future is polled on the
/// main thread, so a timer branch can process pending run-loop sources there
/// without moving the runtime off the main thread.
#[cfg(target_os = "macos")]
mod main_run_loop {
    use std::os::raw::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(
            mode: *const c_void,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> isize;
    }

    pub fn pump() {
        unsafe {
            let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.0, 1);
        }
    }
}

fn parse_format(s: &str) -> Result<FormatRequest, String> {
    let (dims, fps) = match s.split_once('@') {
        Some((d, f)) => (
            d,
            Some(
                f.parse::<f64>()
                    .map_err(|_| format!("invalid fps '{f}' in format '{s}'"))?,
            ),
        ),
        None => (s, None),
    };
    let (w, h) = dims
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("invalid format '{s}': expected WIDTHxHEIGHT[@FPS]"))?;
    let width = w
        .parse::<u32>()
        .map_err(|_| format!("invalid width '{w}' in format '{s}'"))?;
    let height = h
        .parse::<u32>()
        .map_err(|_| format!("invalid height '{h}' in format '{s}'"))?;
    if width == 0 || height == 0 {
        return Err(format!("invalid format '{s}': dimensions must be > 0"));
    }
    Ok(FormatRequest {
        width: Some(width),
        height: Some(height),
        fps,
        fourcc: None,
    })
}

fn parse_control_value(text: &str, ty: ValueType) -> Result<ControlValue, String> {
    match ty {
        ValueType::Bool => match text {
            "true" | "1" | "on" | "yes" => Ok(ControlValue::Bool(true)),
            "false" | "0" | "off" | "no" => Ok(ControlValue::Bool(false)),
            _ => Err(format!("expected a boolean, got '{text}'")),
        },
        ValueType::Int => text
            .parse::<i64>()
            .map(ControlValue::Int)
            .map_err(|_| format!("expected an integer, got '{text}'")),
        ValueType::Float => text
            .parse::<f64>()
            .map(ControlValue::Float)
            .map_err(|_| format!("expected a number, got '{text}'")),
    }
}

struct App {
    registry: Arc<Registry>,
    captures: CaptureDir,
    audit: AuditLog,
    _lock: ConfigLock,
}

async fn build_app(config_dir: PathBuf) -> Result<App, Box<dyn std::error::Error>> {
    let lock = ConfigLock::acquire(&config_dir)?;
    let backend = Arc::new(NokhwaBackend::new());
    let registry = Arc::new(Registry::new(
        backend,
        RegistryConfig::with_config_dir(config_dir.clone()),
    ));
    registry.refresh().await?;
    let captures = CaptureDir::new(config_dir.join("captures"))?;
    Ok(App {
        registry,
        captures,
        audit: AuditLog::new(config_dir),
        _lock: lock,
    })
}

/// Serve immediately: tools answer `tcc_pending` until the background
/// enumeration finishes, so the MCP handshake never waits on the TCC prompt.
async fn build_serving_app(config_dir: PathBuf) -> Result<App, Box<dyn std::error::Error>> {
    let lock = ConfigLock::acquire(&config_dir)?;
    let backend = Arc::new(NokhwaBackend::new());
    let registry = Arc::new(Registry::new(
        backend,
        RegistryConfig::with_config_dir(config_dir.clone()),
    ));
    let captures = CaptureDir::new(config_dir.join("captures"))?;
    let refresh = registry.clone();
    tokio::spawn(async move {
        if let Err(e) = refresh.refresh().await {
            tracing::error!(error = %e, "startup camera enumeration failed; serving errors until retry");
        }
    });
    Ok(App {
        registry,
        captures,
        audit: AuditLog::new(config_dir),
        _lock: lock,
    })
}

fn backend_source() -> &'static str {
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

async fn cmd_cameras(app: &App) -> Result<(), Box<dyn std::error::Error>> {
    let summaries = app.registry.list().await;
    if summaries.is_empty() {
        println!("no cameras found");
        return Ok(());
    }
    for s in summaries {
        println!(
            "{}\n  human name: {}\n  backend: {}  index: {}  status: {:?}\n  unique id: {}",
            s.name,
            s.human_name,
            s.backend,
            s.index,
            s.status,
            s.unique_string.as_deref().unwrap_or("(none)")
        );
        match app.registry.capabilities(&s.name).await {
            Ok(caps) => {
                let mut formats = caps.formats.clone();
                formats
                    .sort_by_key(|f| std::cmp::Reverse(u64::from(f.width) * u64::from(f.height)));
                let top: Vec<String> = formats
                    .iter()
                    .take(8)
                    .map(|f| format!("{}x{}@{} {}", f.width, f.height, f.fps, f.fourcc))
                    .collect();
                println!("  formats: {}", top.join(", "));
                let ids: Vec<String> = caps.controls.iter().map(|c| c.id.clone()).collect();
                println!("  controls: {}", ids.join(", "));
            }
            Err(e) => println!("  capabilities error: {e}"),
        }
        println!();
    }
    Ok(())
}

async fn cmd_capture(
    app: &App,
    camera: &str,
    format: Option<String>,
    out: Option<PathBuf>,
    lock_exposure: bool,
    settle_ms: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = app.registry.resolve(camera).await?;
    let req = CaptureRequest {
        format: match format {
            Some(f) => Some(parse_format(&f)?),
            None => None,
        },
        controls: Vec::new(),
        lock_exposure,
        pinned_modes: app.registry.auto_modes_pinned(&summary.name).await,
    };
    let settle = SettleConfig {
        settle_ms,
        ..SettleConfig::default()
    };
    let open_format = req.format.clone();
    let outcome = app
        .registry
        .capture_settling_with_format(&summary.name, open_format, move |session, warm| {
            pipeline::run_capture(session, warm, &req, &settle)
        })
        .await?
        .0;

    let path = match out {
        Some(p) => {
            webcam_mcp::imageio::write_png_path(&p, &outcome.frame)?;
            p
        }
        None => {
            let stem = format!(
                "{}_{}",
                summary.name,
                chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ")
            );
            app.captures.write_png(&outcome.frame, &stem)?
        }
    };
    println!(
        "{}",
        serde_json::json!({
            "camera": summary.name,
            "file_path": path.display().to_string(),
            "actual_width": outcome.actual_format.width,
            "actual_height": outcome.actual_format.height,
            "fourcc": outcome.actual_format.fourcc,
            "fps": outcome.actual_format.fps,
            "settle_ms_used": outcome.settle_ms_used,
            "warm": outcome.warm,
            "exposure_locked": outcome.exposure_locked,
            "exposure_lock_reason": outcome.exposure_lock_reason,
            "controls_applied": outcome.controls_applied,
            "controls_rejected": outcome.controls_rejected,
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "source": backend_source(),
        })
    );
    Ok(())
}

async fn cmd_controls(app: &App, camera: &str) -> Result<(), Box<dyn std::error::Error>> {
    let summary = app.registry.resolve(camera).await?;
    let (format, controls) = app.registry.settings(&summary.name).await?;
    println!(
        "{}: {}x{}@{} {}",
        summary.name, format.width, format.height, format.fps, format.fourcc
    );
    for c in controls {
        let current = c
            .current
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "(unknown)".into());
        let range = c
            .range
            .as_ref()
            .map(|r| format!(" [{}, {}]", r.min, r.max))
            .unwrap_or_default();
        println!(
            "  {:<24} {:<10} {}{}",
            c.id,
            format!("{:?}", c.value_type).to_lowercase(),
            current,
            range
        );
    }
    Ok(())
}

async fn cmd_set(
    app: &App,
    camera: &str,
    assignments: Vec<String>,
    persist: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let summary = app.registry.resolve(camera).await?;
    let (_, descriptors) = app.registry.settings(&summary.name).await?;
    let mut controls = Vec::new();
    for a in assignments {
        let (id, value) = a
            .split_once('=')
            .ok_or_else(|| format!("invalid assignment '{a}': expected id=value"))?;
        let ty = descriptors
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.value_type)
            .ok_or_else(|| format!("unknown control '{id}' for this camera"))?;
        controls.push((id.to_string(), parse_control_value(value, ty)?));
    }
    let outcome = app
        .registry
        .set_settings(&summary.name, controls, persist)
        .await?;
    for change in &outcome.applied {
        let old = change
            .old
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "(unknown)".into());
        println!("applied  {}: {} -> {}", change.id, old, change.new);
    }
    for r in &outcome.rejected {
        eprintln!("rejected {}: {} ({})", r.id, r.message, r.code);
    }
    if !outcome.rejected.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    init_tracing();
    let cli = Cli::parse();
    let config_dir = cli.config_dir.clone().unwrap_or_else(default_config_dir);

    #[cfg(target_os = "macos")]
    let result = {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::select! {
            result = run(cli, config_dir) => result,
            _ = async {
                loop {
                    tick.tick().await;
                    main_run_loop::pump();
                }
            } => unreachable!("the run-loop pump never completes"),
        }
    };
    #[cfg(not(target_os = "macos"))]
    let result = run(cli, config_dir).await;

    if let Err(e) = result {
        eprintln!("webcam-mcp: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli, config_dir: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => {
            let app = build_serving_app(config_dir).await?;
            server::serve_stdio(
                app.registry,
                Arc::new(app.captures),
                Arc::new(app.audit),
                SettleConfig::default(),
                backend_source(),
            )
            .await?;
        }
        Command::Cameras => {
            let app = build_app(config_dir).await?;
            cmd_cameras(&app).await?;
        }
        Command::Capture {
            camera,
            format,
            out,
            no_lock_exposure,
            settle,
        } => {
            let app = build_app(config_dir).await?;
            cmd_capture(&app, &camera, format, out, !no_lock_exposure, settle).await?;
        }
        Command::Controls { camera } => {
            let app = build_app(config_dir).await?;
            cmd_controls(&app, &camera).await?;
        }
        Command::Set {
            camera,
            assignments,
            persist,
        } => {
            let app = build_app(config_dir).await?;
            cmd_set(&app, &camera, assignments, persist).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_format_accepts_dims_and_optional_fps() {
        let f = parse_format("1920x1080").unwrap();
        assert_eq!(f.width, Some(1920));
        assert_eq!(f.height, Some(1080));
        assert_eq!(f.fps, None);
        let f = parse_format("640x480@30").unwrap();
        assert_eq!(f.fps, Some(30.0));
    }

    #[test]
    fn parse_format_rejects_garbage() {
        assert!(parse_format("1920").is_err());
        assert!(parse_format("0x480").is_err());
        assert!(parse_format("1920x1080@abc").is_err());
    }

    #[test]
    fn parse_control_value_respects_descriptor_type() {
        assert_eq!(
            parse_control_value("1", ValueType::Bool).unwrap(),
            ControlValue::Bool(true)
        );
        assert_eq!(
            parse_control_value("70", ValueType::Int).unwrap(),
            ControlValue::Int(70)
        );
        assert_eq!(
            parse_control_value("0.5", ValueType::Float).unwrap(),
            ControlValue::Float(0.5)
        );
        assert!(parse_control_value("abc", ValueType::Int).is_err());
    }
}
