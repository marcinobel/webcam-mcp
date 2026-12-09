#![allow(unexpected_cfgs)]
//! Real-hardware proof tests (plan §9/§10). Explicitly:
//!
//!   cargo test --test backend_hardware -- --ignored --nocapture --test-threads=1
//!
//! The tests share the physical cameras, so they must run serially. They
//! exercise the actual cameras attached to this machine.

use std::collections::HashSet;
use std::time::Instant;
use webcam_mcp::backend::nokhwa::NokhwaBackend;
use webcam_mcp::backend::{CameraBackend, ControlValue, Error, FormatRequest};
use webcam_mcp::pipeline::{self, CaptureRequest, SettleConfig};

#[test]
#[ignore]
fn enumerate_real_cameras() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate cameras");
    println!("\n=== ENUMERATION ({} cameras) ===", cameras.len());
    for c in &cameras {
        println!(
            "index={} name={:?} unique={:?}",
            c.index, c.human_name, c.unique_string
        );
        match backend.capabilities(c) {
            Ok(caps) => {
                println!(
                    "  formats: {} — top: {:?}",
                    caps.formats.len(),
                    caps.formats
                        .iter()
                        .take(6)
                        .map(|f| format!("{}x{}@{} {}", f.width, f.height, f.fps, f.fourcc))
                        .collect::<Vec<_>>()
                );
                println!(
                    "  controls: {:?}",
                    caps.controls
                        .iter()
                        .map(|c| c.id.clone())
                        .collect::<Vec<_>>()
                );
            }
            Err(e) => println!("  capabilities error: {e}"),
        }
    }
    assert!(!cameras.is_empty(), "no cameras found");
    assert!(
        cameras
            .iter()
            .any(|c| c.human_name.to_lowercase().contains("macbook")),
        "built-in camera missing"
    );
    let s600s: Vec<_> = cameras
        .iter()
        .filter(|c| c.human_name.to_lowercase().contains("s600"))
        .collect();
    assert!(!s600s.is_empty(), "S600 missing");

    // Day-1 identity probe (plan §5): are the two S600s distinguishable?
    println!("\nS600 count: {}", s600s.len());
    if s600s.len() >= 2 {
        let ids: Vec<_> = s600s.iter().map(|c| c.unique_string.clone()).collect();
        let distinct = ids.iter().collect::<HashSet<_>>().len() == ids.len();
        println!("S600 unique ids: {ids:?} — distinct: {distinct}");
        assert!(
            distinct,
            "two S600s are NOT distinguishable by identity — registry must bind by name+index"
        );
    }
}

#[test]
#[ignore]
fn grab_single_frame() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");
    println!(
        "Using camera: {:?} (index {}, unique {:?})",
        cam.human_name, cam.index, cam.unique_string
    );
    let fmt = FormatRequest {
        width: Some(640),
        height: Some(480),
        fps: None,
        fourcc: None,
    };
    let mut session = backend.open(cam, Some(&fmt)).expect("open camera");
    let actual = session.active_format().expect("active format");
    println!("Active format: {actual:?}");
    assert_eq!(
        (actual.width, actual.height),
        (640, 480),
        "requested format was not applied"
    );
    let t0 = Instant::now();
    let frame = session.grab().expect("grab frame");
    let dt = t0.elapsed();
    println!(
        "Grabbed {}x{} rgb={} bytes in {:?}",
        frame.width,
        frame.height,
        frame.rgb.len(),
        dt
    );
    assert_eq!(
        (frame.width, frame.height),
        (640, 480),
        "frames do not match the requested format"
    );
    assert!(frame.width > 0 && frame.height > 0);
    assert_eq!(frame.rgb.len(), (frame.width * frame.height * 3) as usize);
    assert!(frame.rgb.iter().any(|&b| b != 0), "frame is all black");
    let png = webcam_mcp::imageio::encode_png(&frame).expect("encode png");
    let proof =
        std::env::temp_dir().join(format!("webcam-mcp-proof-s600-{}.png", std::process::id()));
    std::fs::write(&proof, &png).expect("write png");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&proof, std::fs::Permissions::from_mode(0o600));
    }
    println!("Wrote {} ({} bytes)", proof.display(), png.len());
    let _ = std::fs::remove_file(&proof);
    session.close().ok();
}

#[test]
#[ignore]
fn cold_capture_reenables_auto_exposure() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");
    let fmt = FormatRequest {
        width: Some(640),
        height: Some(480),
        fps: None,
        fourcc: None,
    };
    let mut session = backend.open(cam, Some(&fmt)).expect("open camera");
    session
        .set_control("exposure_auto", ControlValue::Bool(false))
        .expect("lock exposure before the cold capture");

    let cfg = SettleConfig {
        settle_ms: 300,
        lock_delay_ms: 0,
        ..Default::default()
    };
    let req = CaptureRequest {
        lock_exposure: false,
        ..Default::default()
    };
    let out = pipeline::run_capture(session.as_mut(), false, &req, &cfg).expect("cold capture");
    assert!(!out.warm, "a fresh session must take the cold path");
    assert!(
        !out.exposure_locked,
        "cold path must re-enter auto exposure: {out:?}"
    );
    assert!(out.exposure_lock_reason.is_none());

    let controls = session.controls().expect("controls after capture");
    let exposure_auto = controls
        .iter()
        .find(|c| c.id == "exposure_auto")
        .and_then(|c| c.current.clone());
    assert_eq!(exposure_auto, Some(ControlValue::Bool(true)));
    println!(
        "cold capture re-entered auto exposure; settle={}ms frame={}x{}",
        out.settle_ms_used, out.frame.width, out.frame.height
    );
    session.close().ok();
}

#[test]
#[ignore]
fn format_requests_match_or_reject() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");

    for (width, height, fps) in [
        (640, 480, None),
        (1280, 720, None),
        (1920, 1080, Some(30.0)),
        (1920, 1080, Some(60.0)),
    ] {
        let request = FormatRequest {
            width: Some(width),
            height: Some(height),
            fps,
            fourcc: None,
        };
        let mut session = backend
            .open(cam, Some(&request))
            .unwrap_or_else(|e| panic!("open {width}x{height}@{fps:?} failed: {e}"));
        let actual = session.active_format().expect("active format");
        assert_eq!(
            (actual.width, actual.height),
            (width, height),
            "requested {width}x{height}, got {actual:?}"
        );
        assert!(
            !actual.fps_estimated,
            "macOS reports a real duration; fps must not be estimated"
        );
        if let Some(fps) = fps {
            assert!(
                (actual.fps - fps).abs() < 0.5,
                "requested {fps} fps, got {}",
                actual.fps
            );
        }
        let frame = session.grab().expect("grab");
        assert_eq!(
            (frame.width, frame.height),
            (width, height),
            "frame does not match the active format"
        );
        println!(
            "format OK: {width}x{height} requested {fps:?} -> {}x{}@{} {}",
            actual.width, actual.height, actual.fps, actual.fourcc
        );
        session.close().ok();
    }

    // An explicit rate the device cannot do must be rejected, not silently
    // promoted to the nearest supported rate.
    let unsupported = FormatRequest {
        width: Some(1920),
        height: Some(1080),
        fps: Some(120.0),
        fourcc: None,
    };
    match backend.open(cam, Some(&unsupported)) {
        Err(Error::NotSupportedByCamera { .. }) => {
            println!("120 fps rejected as expected");
        }
        Ok(_) => panic!("120 fps should be rejected, but open succeeded"),
        Err(e) => panic!("120 fps should be rejected, got {e}"),
    }

    // A rate strictly inside a continuous range (the built-in 1280x720 is
    // 15–30) must be set exactly, not rounded to an endpoint.
    let builtin = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("macbook"))
        .expect("built-in camera present");
    let mid_rate = FormatRequest {
        width: Some(1280),
        height: Some(720),
        fps: Some(20.0),
        fourcc: None,
    };
    let mut session = backend
        .open(builtin, Some(&mid_rate))
        .expect("open built-in 1280x720@20");
    let actual = session.active_format().expect("active format");
    assert_eq!((actual.width, actual.height), (1280, 720));
    assert!(
        (actual.fps - 20.0).abs() < 0.5,
        "requested 20 fps, got {}",
        actual.fps
    );
    println!(
        "mid-range fps OK: 1280x720@20 -> {}x{}@{}",
        actual.width, actual.height, actual.fps
    );
    session.close().ok();
}

#[test]
#[ignore]
fn set_format_rebuilds_and_restores_on_failure() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");

    let start = FormatRequest {
        width: Some(640),
        height: Some(480),
        fps: None,
        fourcc: None,
    };
    let mut session = backend.open(cam, Some(&start)).expect("open 640x480");
    let changed = FormatRequest {
        width: Some(1280),
        height: Some(720),
        fps: None,
        fourcc: None,
    };
    let active = session.set_format(&changed).expect("set 1280x720");
    assert_eq!((active.width, active.height), (1280, 720));
    let frame = session.grab().expect("grab after format change");
    assert_eq!((frame.width, frame.height), (1280, 720));

    let unsupported = FormatRequest {
        width: Some(1920),
        height: Some(1080),
        fps: Some(120.0),
        fourcc: None,
    };
    let err = session
        .set_format(&unsupported)
        .expect_err("120 fps must be rejected");
    assert!(
        matches!(err, Error::NotSupportedByCamera { .. }),
        "unexpected error: {err}"
    );
    let restored = session.active_format().expect("active after failure");
    assert_eq!(
        (restored.width, restored.height),
        (1280, 720),
        "a failed format change must keep the working format"
    );
    let frame = session.grab().expect("grab after failed change");
    assert_eq!((frame.width, frame.height), (1280, 720));
    println!("set_format: 640x480 -> 1280x720; 120 fps rejected and old format restored");
    session.close().ok();
}

#[test]
#[ignore]
fn unknown_and_read_only_controls_have_distinct_codes() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");
    let mut session = backend.open(cam, None).expect("open camera");

    let unknown = session
        .set_control("definitely_not_a_control", ControlValue::Bool(true))
        .expect_err("unknown control must fail");
    assert_eq!(unknown.code(), "not_supported_by_camera");
    let read_only = session
        .set_control("iso", ControlValue::Int(200))
        .expect_err("read-only control must fail");
    assert_eq!(read_only.code(), "not_exposed_by_backend");
    println!("unknown -> not_supported_by_camera; iso -> not_exposed_by_backend");
    session.close().ok();
}

#[test]
#[ignore]
fn diagnostics() {
    println!("nokhwa_check() = {}", nokhwa::nokhwa_check());
}

/// Plan §4.4: the registry moves a session between blocking threads (open on
/// one, capture on another) under the per-camera reservation. Prove the
/// `Send` claim with a real device.
#[test]
#[ignore]
fn session_moves_between_blocking_threads() {
    let backend = std::sync::Arc::new(NokhwaBackend::new());
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present")
        .clone();

    let mut session = {
        let backend = backend.clone();
        let cam = cam.clone();
        std::thread::spawn(move || backend.open(&cam, None).expect("open on thread A"))
            .join()
            .expect("open thread")
    };
    let frame = std::thread::spawn(move || {
        let frame = session.grab().expect("grab on thread B");
        session.close().ok();
        frame
    })
    .join()
    .expect("capture thread");
    assert!(frame.width > 0 && frame.height > 0);
    println!(
        "session moved A→B and captured {}x{}",
        frame.width, frame.height
    );
}

/// Plan §2.6: external/older cameras omit parts of the manual-control API.
/// Probe the optional selectors and prove `get_controls()` is safe on every
/// attached camera (an unknown selector would abort, not error).
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn optional_control_selectors_are_probed() {
    use nokhwa_bindings_macos::AVCaptureDevice;
    use objc::{sel, sel_impl};

    let selectors = [
        ("focusMode", sel!(focusMode)),
        ("isFocusModeSupported:", sel!(isFocusModeSupported:)),
        ("lensPosition", sel!(lensPosition)),
        (
            "setFocusModeLockedWithLensPosition:completionHandler:",
            sel!(setFocusModeLockedWithLensPosition:completionHandler:),
        ),
        ("exposureMode", sel!(exposureMode)),
        ("exposureTargetBias", sel!(exposureTargetBias)),
        (
            "setExposureTargetBias:completionHandler:",
            sel!(setExposureTargetBias:completionHandler:),
        ),
        ("videoZoomFactor", sel!(videoZoomFactor)),
        ("setVideoZoomFactor:", sel!(setVideoZoomFactor:)),
        ("whiteBalanceMode", sel!(whiteBalanceMode)),
        ("isTorchAvailable", sel!(isTorchAvailable)),
        ("isLowLightBoostSupported", sel!(isLowLightBoostSupported)),
        (
            "isGeometricDistortionCorrectionSupported",
            sel!(isGeometricDistortionCorrectionSupported),
        ),
        (
            "isFaceDrivenAutoExposureEnabled",
            sel!(isFaceDrivenAutoExposureEnabled),
        ),
    ];

    let infos = nokhwa::query(nokhwa::utils::ApiBackend::AVFoundation).expect("query");
    assert!(!infos.is_empty(), "no cameras found");
    for info in &infos {
        let dev = AVCaptureDevice::new(info.index()).expect("device");
        let missing: Vec<&str> = selectors
            .iter()
            .filter(|(_, s)| !dev.responds_to(*s))
            .map(|(name, _)| *name)
            .collect();
        println!(
            "{}: {} of {} optional selectors absent {:?}",
            info.human_name(),
            missing.len(),
            selectors.len(),
            missing
        );
    }

    // The real guard: reading every control must not abort on any camera.
    let backend = NokhwaBackend::new();
    for cam in backend.list().expect("list") {
        let caps = backend.capabilities(&cam).expect("capabilities");
        println!("{}: {} controls", cam.human_name, caps.controls.len());
    }
}

/// Plan §2.6: every write is read back; applied means the device reported the
/// new value within tolerance. Restores the auto modes afterwards.
#[cfg(target_os = "macos")]
fn exercise_manual_controls(backend: &NokhwaBackend, cam: &webcam_mcp::backend::CameraDescriptor) {
    fn current(controls: &[webcam_mcp::backend::ControlDescriptor], id: &str) -> ControlValue {
        controls
            .iter()
            .find(|c| c.id == id)
            .and_then(|c| c.current.clone())
            .unwrap_or_else(|| panic!("control {id} missing"))
    }

    let mut session = backend.open(cam, None).expect("open camera");

    for (id, off, on) in [
        ("focus_auto", false, true),
        ("exposure_auto", false, true),
        ("whitebalance_auto", false, true),
    ] {
        let controls = session.controls().expect("controls");
        let Some(desc) = controls.iter().find(|c| c.id == id) else {
            println!("{id}: not reported on this camera; skipped");
            continue;
        };
        if !desc.manual_supported && !desc.auto_supported {
            println!("{id}: read-only on this camera; skipped");
            continue;
        }
        session
            .set_control(id, ControlValue::Bool(off))
            .unwrap_or_else(|e| panic!("{id}=off rejected: {e}"));
        let controls = session.controls().expect("controls");
        assert_eq!(
            current(&controls, id),
            ControlValue::Bool(off),
            "{id} did not read back off"
        );
        session
            .set_control(id, ControlValue::Bool(on))
            .unwrap_or_else(|e| panic!("{id}=on rejected: {e}"));
        let controls = session.controls().expect("controls");
        assert_eq!(
            current(&controls, id),
            ControlValue::Bool(on),
            "{id} did not read back on"
        );
        println!("{id}: off/on read back");
    }

    let controls = session.controls().expect("controls");
    if let Some(zoom) = controls.iter().find(|c| c.id == "zoom_digital") {
        if let Some(range) = &zoom.range {
            if range.max > range.min {
                let target = if (range.max - 1.0).abs() > 0.1 {
                    1.0
                } else {
                    (range.min + range.max) / 2.0
                };
                session
                    .set_control("zoom_digital", ControlValue::Float(target))
                    .unwrap_or_else(|e| panic!("zoom {target} rejected: {e}"));
                let got = current(&session.controls().expect("controls"), "zoom_digital");
                match got {
                    ControlValue::Float(v) => assert!(
                        (v - target).abs() < 0.02,
                        "zoom read back {v}, wanted {target}"
                    ),
                    other => panic!("zoom read back as {other}"),
                }
                println!("zoom_digital: set {target} and read back");
                if (range.min - 1.0).abs() < f64::EPSILON || range.min <= 1.0 {
                    session
                        .set_control("zoom_digital", ControlValue::Float(1.0))
                        .ok();
                }
            } else {
                println!("zoom_digital: fixed at {target}", target = range.min);
            }
        }
    }

    let controls = session.controls().expect("controls");
    if let Some(bias) = controls.iter().find(|c| c.id == "exposure_target_bias") {
        if let Some(range) = &bias.range {
            if range.max <= range.min {
                println!("exposure_target_bias: fixed at {}; skipped", range.min);
            } else {
                let target: f64 = if range.min < 0.0 {
                    -0.5
                } else if range.max > 0.0 {
                    0.5
                } else {
                    0.0
                };
                let target = target.clamp(range.min, range.max);
                session
                    .set_control("exposure_target_bias", ControlValue::Float(target))
                    .unwrap_or_else(|e| panic!("bias {target} rejected: {e}"));
                let got = current(
                    &session.controls().expect("controls"),
                    "exposure_target_bias",
                );
                match got {
                    ControlValue::Float(v) => assert!(
                        (v - target).abs() < 0.15,
                        "bias read back {v}, wanted {target}"
                    ),
                    other => panic!("bias read back as {other}"),
                }
                println!("exposure_target_bias: set {target} and read back");
                session
                    .set_control("exposure_target_bias", ControlValue::Float(0.0))
                    .ok();
            }
        }
    }

    let controls = session.controls().expect("controls");
    if let Some(focus) = controls.iter().find(|c| c.id == "focus_manual") {
        if focus.manual_supported && focus.range.is_some() {
            let target = 0.5;
            session
                .set_control("focus_manual", ControlValue::Float(target))
                .unwrap_or_else(|e| panic!("focus_manual {target} rejected: {e}"));
            let got = current(&session.controls().expect("controls"), "focus_manual");
            match got {
                ControlValue::Float(v) => assert!(
                    (v - target).abs() < 0.06,
                    "focus_manual read back {v}, wanted {target}"
                ),
                other => panic!("focus_manual read back as {other}"),
            }
            println!("focus_manual: set {target} and read back");
        } else {
            println!("focus_manual: not manually supported; selector guard covered it");
        }
    }

    session
        .set_control("focus_auto", ControlValue::Bool(true))
        .ok();
    session.close().ok();
}

#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn manual_controls_write_and_read_back() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    assert!(!cameras.is_empty(), "no cameras found");
    for cam in &cameras {
        println!("--- {} ---", cam.human_name);
        exercise_manual_controls(&backend, cam);
    }
}

/// Regression guard for Objective-C ownership (plan §2.4): every open,
/// format change, and close must release its session, input, output,
/// delegate, and dispatch queue. Leaking one frame buffer per cycle would
/// already exceed the bound below.
#[test]
#[ignore]
fn repeated_open_format_close_cycles_do_not_grow_rss() {
    let backend = NokhwaBackend::new();
    let cameras = backend.list().expect("enumerate");
    let cam = cameras
        .iter()
        .find(|c| c.human_name.to_lowercase().contains("s600"))
        .expect("S600 present");

    let rss_mb = || -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
            / 1024
    };

    let small = FormatRequest {
        width: Some(640),
        height: Some(480),
        fps: None,
        fourcc: None,
    };
    let large = FormatRequest {
        width: Some(1280),
        height: Some(720),
        fps: None,
        fourcc: None,
    };

    let cycle = |open_with: &FormatRequest, change_to: &FormatRequest| {
        let mut session = backend.open(cam, Some(open_with)).expect("open");
        let changed = session.set_format(change_to).expect("set format");
        let frame = session.grab().expect("grab");
        assert_eq!(
            (frame.width, frame.height),
            (changed.width, changed.height),
            "frame does not match the active format"
        );
        session.close().ok();
    };

    // Warm up one-time allocations (class registration, AVFoundation
    // framework caches) before taking the baseline.
    for _ in 0..5 {
        cycle(&small, &large);
    }
    let before = rss_mb();
    for i in 0..100 {
        if i % 2 == 0 {
            cycle(&small, &large);
        } else {
            cycle(&large, &small);
        }
        if (i + 1) % 20 == 0 {
            println!("cycle {}: RSS {} MB", i + 1, rss_mb());
        }
    }
    let after = rss_mb();
    println!("100 open/format/grab/close cycles: RSS {before} MB -> {after} MB");
    assert!(
        after < before + 50,
        "RSS grew {before} -> {after} MB over 100 cycles (ObjC object leak?)"
    );
}
