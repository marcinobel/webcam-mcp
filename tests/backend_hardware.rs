//! Real-hardware proof tests (plan §9/§10). Explicitly:
//!
//!   cargo test --test backend_hardware -- --ignored --nocapture --test-threads=1
//!
//! The tests share the physical cameras, so they must run serially. They
//! exercise the actual cameras attached to this machine.

use std::collections::HashSet;
use std::time::Instant;
use webcam_mcp::backend::nokhwa::NokhwaBackend;
use webcam_mcp::backend::{CameraBackend, ControlValue, FormatRequest};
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
    std::fs::write("/tmp/webcam-mcp-proof-s600.png", &png).expect("write png");
    println!("Wrote /tmp/webcam-mcp-proof-s600.png ({} bytes)", png.len());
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
fn diagnostics() {
    println!("nokhwa_check() = {}", nokhwa::nokhwa_check());
}
