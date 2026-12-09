//! Direct AVFoundation format probe (diagnostic for the nokhwa 0.10.11
//! compatible_list_by_resolution bug). Run:
//!   cargo test --test avf_probe -- --ignored --nocapture
#![allow(unexpected_cfgs)] // objc 0.2's msg_send! probes `cargo-clippy`

#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn dump_supported_formats() {
    use nokhwa::utils::CameraIndex;
    use nokhwa_bindings_macos::AVCaptureDevice;

    for idx in 0..4u32 {
        match AVCaptureDevice::new(&CameraIndex::Index(idx)) {
            Ok(dev) => {
                println!("\n=== device {idx}: {:?} ===", dev.info().human_name());
                match dev.supported_formats() {
                    Ok(formats) => {
                        println!("{} formats", formats.len());
                        for f in &formats {
                            println!(
                                "  {}x{} @ {} fps  {:?}",
                                f.width(),
                                f.height(),
                                f.frame_rate(),
                                f.format()
                            );
                        }
                    }
                    Err(e) => println!("supported_formats error: {e}"),
                }
            }
            Err(e) => {
                println!("device {idx}: {e}");
                break;
            }
        }
    }
}

/// Which of the listed formats does `set_all` actually accept? The bindings
/// only match a range's *max* fps, so min-of-range entries in `fps_list`
/// should fail here.
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn probe_settable_formats() {
    use nokhwa::utils::{CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType};
    use nokhwa_bindings_macos::AVCaptureDevice;

    const WANTED_FORMATS: &[FrameFormat] = &[
        FrameFormat::MJPEG,
        FrameFormat::YUYV,
        FrameFormat::NV12,
        FrameFormat::GRAY,
        FrameFormat::RAWRGB,
        FrameFormat::RAWBGR,
    ];

    for idx in 0..3u32 {
        let dev = match AVCaptureDevice::new(&CameraIndex::Index(idx)) {
            Ok(d) => d,
            Err(e) => {
                println!("device {idx}: {e}");
                break;
            }
        };
        println!("\n=== device {idx}: {:?} ===", dev.info().human_name());
        let mut formats = dev.supported_formats().unwrap();
        formats.sort_by_key(|f| (f.width(), f.height(), f.frame_rate(), f.format()));
        formats.dedup_by(|a, b| {
            a.width() == b.width()
                && a.height() == b.height()
                && a.frame_rate() == b.frame_rate()
                && a.format() == b.format()
        });
        for f in formats {
            let res = nokhwa::Camera::new(
                CameraIndex::Index(idx),
                RequestedFormat::with_formats(RequestedFormatType::Exact(f), WANTED_FORMATS),
            );
            match res {
                Ok(_cam) => println!(
                    "  OK   {}x{} @ {} {:?}",
                    f.width(),
                    f.height(),
                    f.frame_rate(),
                    f.format()
                ),
                Err(e) => println!(
                    "  FAIL {}x{} @ {} {:?} — {e}",
                    f.width(),
                    f.height(),
                    f.frame_rate(),
                    f.format()
                ),
            }
        }
    }
}

/// Does `set_all` + `open_stream` really apply the requested frame rate?
/// nokhwa's `active_format()` returns the range maximum, so read the device's
/// `activeVideoMinFrameDuration` directly.
#[cfg(target_os = "macos")]
#[test]
#[ignore]
fn probe_configured_frame_rate() {
    use nokhwa::utils::{CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType};
    use nokhwa_bindings_macos::AVCaptureDevice;
    use objc::{msg_send, sel, sel_impl};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    fn min_fps(dev: &AVCaptureDevice) -> f64 {
        let d: CMTime = unsafe { msg_send![dev.inner(), activeVideoMinFrameDuration] };
        println!(
            "  minFrameDuration value={} timescale={} -> {:.3} fps",
            d.value,
            d.timescale,
            f64::from(d.timescale) / d.value as f64
        );
        f64::from(d.timescale) / d.value as f64
    }

    const WANTED: &[FrameFormat] = &[FrameFormat::YUYV];
    for idx in 0..3u32 {
        let Ok(dev) = AVCaptureDevice::new(&CameraIndex::Index(idx)) else {
            break;
        };
        println!("\n=== device {idx}: {:?} ===", dev.info().human_name());
        let _ = min_fps(&dev); // before
        let target = nokhwa::utils::CameraFormat::new_from(1920, 1080, FrameFormat::YUYV, 30);
        let mut cam = match nokhwa::Camera::new(
            CameraIndex::Index(idx),
            RequestedFormat::with_formats(RequestedFormatType::Exact(target), WANTED),
        ) {
            Ok(c) => c,
            Err(e) => {
                println!("  new(Exact 30) failed: {e}");
                continue;
            }
        };
        println!("  after new: camera_format={}", cam.camera_format());
        let _ = min_fps(&dev);
        if let Err(e) = cam.open_stream() {
            println!("  open_stream failed: {e}");
            continue;
        }
        println!("  after open_stream: camera_format={}", cam.camera_format());
        let _ = min_fps(&dev);
    }
}
