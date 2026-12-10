//! Image encode/downscale (plan §3, §6, §12).
//!
//! - Full-res file: PNG (lossless default) into the captures dir.
//! - Inline: JPEG q≈85, downscaled to `max_inline_width` with the **triangle**
//!   resize filter; never upscales.
//! - Encoding happens outside any registry lock (plan §6).

use crate::backend::{Error, Frame, Result};
use image::ImageEncoder;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Pixel rectangle in the captured frame. Coordinates are top-left based.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
}

/// One PNG or MP4 in the confined captures directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct CaptureFile {
    pub name: String,
    pub kind: MediaKind,
    pub bytes: u64,
    /// Modification time in milliseconds since the Unix epoch (0 if unknown).
    pub modified_ms: u64,
}

/// Quality signals computed from the delivered (possibly cropped) frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, schemars::JsonSchema)]
pub struct FrameStats {
    /// Mean luma, 0..=255 (BT.601 weights).
    pub mean_luma: f64,
    /// Variance of the 3x3 Laplacian on luma. Higher is sharper; 0 is flat.
    pub sharpness: f64,
}

/// Crop to `region`, or clone the full frame when `region` is `None`.
pub fn crop_frame(frame: &Frame, region: Option<Region>) -> Result<Frame> {
    let Some(r) = region else {
        return Ok(frame.clone());
    };
    validate_region(frame.width, frame.height, r)?;
    let mut rgb = Vec::with_capacity((r.width as usize) * (r.height as usize) * 3);
    for y in r.y..r.y + r.height {
        let start = ((y as usize * frame.width as usize) + r.x as usize) * 3;
        let end = start + (r.width as usize) * 3;
        rgb.extend_from_slice(&frame.rgb[start..end]);
    }
    Ok(Frame {
        rgb,
        width: r.width,
        height: r.height,
        captured_at: frame.captured_at,
        timestamp: frame.timestamp,
    })
}

pub fn validate_region(frame_width: u32, frame_height: u32, r: Region) -> Result<()> {
    if r.width < 8 || r.height < 8 {
        return Err(Error::InvalidParam(format!(
            "region must be at least 8x8, got {}x{}",
            r.width, r.height
        )));
    }
    if r.width > frame_width || r.height > frame_height {
        return Err(Error::InvalidParam(format!(
            "region {}x{} exceeds frame {}x{}",
            r.width, r.height, frame_width, frame_height
        )));
    }
    if u64::from(r.x) + u64::from(r.width) > u64::from(frame_width)
        || u64::from(r.y) + u64::from(r.height) > u64::from(frame_height)
    {
        return Err(Error::InvalidParam(format!(
            "region x={} y={} {}x{} exceeds frame {}x{}",
            r.x, r.y, r.width, r.height, frame_width, frame_height
        )));
    }
    Ok(())
}

/// Mean luma and Laplacian-variance sharpness for one RGB frame.
pub fn frame_stats(frame: &Frame) -> FrameStats {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 {
        return FrameStats {
            mean_luma: 0.0,
            sharpness: 0.0,
        };
    }
    let luma = |x: usize, y: usize| -> f64 {
        let i = (y * w + x) * 3;
        0.299 * f64::from(frame.rgb[i])
            + 0.587 * f64::from(frame.rgb[i + 1])
            + 0.114 * f64::from(frame.rgb[i + 2])
    };
    let mut sum = 0.0;
    let mut lap_sum = 0.0;
    let mut lap_sq = 0.0;
    let mut lap_n = 0u64;
    for y in 0..h {
        for x in 0..w {
            let center = luma(x, y);
            sum += center;
            if x > 0 && y > 0 && x + 1 < w && y + 1 < h {
                let lap = 4.0 * center
                    - luma(x - 1, y)
                    - luma(x + 1, y)
                    - luma(x, y - 1)
                    - luma(x, y + 1);
                lap_sum += lap;
                lap_sq += lap * lap;
                lap_n += 1;
            }
        }
    }
    let n = (w * h) as f64;
    let sharpness = if lap_n == 0 {
        0.0
    } else {
        let mean = lap_sum / lap_n as f64;
        (lap_sq / lap_n as f64 - mean * mean).max(0.0)
    };
    FrameStats {
        mean_luma: sum / n,
        sharpness,
    }
}

fn rgb_image(frame: &Frame) -> Result<image::RgbImage> {
    image::RgbImage::from_raw(frame.width, frame.height, frame.rgb.clone()).ok_or_else(|| {
        Error::Backend(format!(
            "frame buffer mismatch: {}x{} needs {} bytes, got {}",
            frame.width,
            frame.height,
            (frame.width as usize) * (frame.height as usize) * 3,
            frame.rgb.len()
        ))
    })
}

pub fn encode_png(frame: &Frame) -> Result<Vec<u8>> {
    let img = rgb_image(frame)?;
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(
            img.as_raw(),
            frame.width,
            frame.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| Error::Backend(format!("png encode: {e}")))?;
    Ok(out)
}

/// Downscaled grayscale signature for cheap change detection.
pub fn signature(frame: &Frame, cols: u32, rows: u32) -> Vec<u8> {
    let (cols, rows) = (cols.max(1), rows.max(1));
    let (w, h) = (frame.width.max(1), frame.height.max(1));
    let mut out = Vec::with_capacity((cols * rows) as usize);
    for ry in 0..rows {
        let y0 = ((u64::from(ry) * u64::from(h)) / u64::from(rows)) as u32;
        let y1 = (((u64::from(ry + 1) * u64::from(h)) / u64::from(rows)) as u32)
            .max(y0 + 1)
            .min(h);
        for rx in 0..cols {
            let x0 = ((u64::from(rx) * u64::from(w)) / u64::from(cols)) as u32;
            let x1 = (((u64::from(rx + 1) * u64::from(w)) / u64::from(cols)) as u32)
                .max(x0 + 1)
                .min(w);
            let mut sum = 0u64;
            let mut n = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = ((y as usize * w as usize) + x as usize) * 3;
                    let luma = (299 * u64::from(frame.rgb[i])
                        + 587 * u64::from(frame.rgb[i + 1])
                        + 114 * u64::from(frame.rgb[i + 2]))
                        / 1000;
                    sum += luma;
                    n += 1;
                }
            }
            out.push((sum / n.max(1)) as u8);
        }
    }
    out
}

/// Mean absolute luma difference normalized to 0..=1.
pub fn signature_diff(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| u64::from(x.abs_diff(*y)))
        .sum();
    sum as f64 / (a.len() as f64 * 255.0)
}

/// Encode a JPEG for inline display, downscaled to at most `max_width`
/// (triangle filter, q≈85). Returns `(jpeg bytes, actual width)`.
pub fn encode_jpeg_inline(frame: &Frame, max_width: u32) -> Result<(Vec<u8>, u32)> {
    let img = rgb_image(frame)?;
    let img = if frame.width > max_width {
        let h = ((frame.height as f64) * (max_width as f64 / frame.width as f64))
            .round()
            .max(1.0) as u32;
        image::imageops::resize(&img, max_width, h, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let (w, h) = (img.width(), img.height());
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
        .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| Error::Backend(format!("jpeg encode: {e}")))?;
    Ok((out, w))
}

/// Confined capture directory: `<config>/webcam-mcp/captures` (plan §6 —
/// no model-supplied `dir?` parameter; writes stay under this root).
pub struct CaptureDir {
    root: PathBuf,
}

impl CaptureDir {
    /// Does not touch the filesystem: a read-only config dir must still allow
    /// `list_cameras` and settings reads (plan §2.5). The directory is created
    /// on the first `save: true`.
    pub fn new(root: PathBuf) -> std::io::Result<Self> {
        Ok(Self { root })
    }

    /// Write a full-resolution PNG. `stem` is a file-stem only — separators,
    /// `..`, and leading dots are rejected (`invalid_param`). The write goes
    /// through a temp file + rename so a pre-existing symlink at the target
    /// name is replaced, not followed (confinement, plan §6). The directory is
    /// 0700 and the file 0600 (plan §3.1).
    pub fn write_png(&self, frame: &Frame, stem: &str) -> Result<PathBuf> {
        validate_stem(stem)?;
        create_private_dir(&self.root)?;
        let root = std::fs::canonicalize(&self.root)
            .map_err(|e| Error::Backend(format!("canonicalize {}: {e}", self.root.display())))?;
        let bytes = encode_png(frame)?;
        // `create_new` refuses to follow a pre-existing symlink at the temp
        // path; the pid suffix avoids collisions between concurrent writers.
        let tmp = root.join(format!(".{stem}.{}.png.tmp", std::process::id()));
        let mut file = private_file(true)
            .open(&tmp)
            .map_err(|e| Error::Backend(format!("create {}: {e}", tmp.display())))?;
        use std::io::Write;
        file.write_all(&bytes)
            .map_err(|e| Error::Backend(format!("write {}: {e}", tmp.display())))?;
        drop(file);
        let final_path = root.join(format!("{stem}.png"));
        std::fs::rename(&tmp, &final_path)
            .map_err(|e| Error::Backend(format!("rename {}: {e}", final_path.display())))?;
        Ok(final_path)
    }

    /// Paths for an MP4 being recorded: a `.partial.mp4` temp file and the
    /// final `.mp4` name. The temp is removed first so a stale recording
    /// cannot block the writer.
    pub fn video_paths(&self, stem: &str) -> Result<(PathBuf, PathBuf)> {
        validate_stem(stem)?;
        create_private_dir(&self.root)?;
        let root = std::fs::canonicalize(&self.root)
            .map_err(|e| Error::Backend(format!("canonicalize {}: {e}", self.root.display())))?;
        let tmp = root.join(format!("{stem}.partial.mp4"));
        let _ = std::fs::remove_file(&tmp);
        let final_path = root.join(format!("{stem}.mp4"));
        Ok((tmp, final_path))
    }

    /// Finalize a recorded MP4: enforce 0600 and atomically rename it into the
    /// captures directory. Returns the final path.
    pub fn commit_video(&self, tmp: &Path, final_path: &Path) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
                Error::Backend(format!("set permissions on {}: {e}", tmp.display()))
            })?;
        }
        std::fs::rename(tmp, final_path)
            .map_err(|e| Error::Backend(format!("rename {}: {e}", final_path.display())))?;
        Ok(final_path.to_path_buf())
    }

    /// List PNGs and MP4s newest first. A missing directory is an empty list,
    /// not an error (the captures dir is created lazily on the first save).
    pub fn list(&self, limit: usize) -> Result<(Vec<CaptureFile>, usize)> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
            Err(e) => {
                return Err(Error::Backend(format!(
                    "read captures dir {}: {e}",
                    self.root.display()
                )))
            }
        };
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // `file_type` does not follow symlinks; never list links.
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.contains(".partial.") {
                continue;
            }
            let kind = if name.ends_with(".png") {
                MediaKind::Image
            } else if name.ends_with(".mp4") {
                MediaKind::Video
            } else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            files.push(CaptureFile {
                name,
                kind,
                bytes: meta.len(),
                modified_ms,
            });
        }
        files.sort_by(|a, b| {
            b.modified_ms
                .cmp(&a.modified_ms)
                .then_with(|| a.name.cmp(&b.name))
        });
        let total = files.len();
        files.truncate(limit);
        Ok((files, total))
    }

    /// Resolve a listed media file name to a confined path. Symlinks and
    /// non-media names are rejected; a missing file is `invalid_param`.
    pub fn path_for(&self, name: &str) -> Result<PathBuf> {
        validate_stem(name)?;
        if !name.ends_with(".png") && !name.ends_with(".mp4") {
            return Err(Error::InvalidParam(
                "capture name must end with .png or .mp4".into(),
            ));
        }
        let path = self.root.join(name);
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| Error::InvalidParam(format!("capture '{name}' is not available: {e}")))?;
        if !meta.file_type().is_file() {
            return Err(Error::InvalidParam(format!(
                "capture '{name}' is not a regular file"
            )));
        }
        Ok(path)
    }

    /// Delete one PNG/MP4 by file name. Paths, hidden names, symlinks, and
    /// other extensions are rejected; a missing file returns `false`.
    pub fn delete(&self, name: &str) -> Result<bool> {
        validate_stem(name)?;
        if !name.ends_with(".png") && !name.ends_with(".mp4") {
            return Err(Error::InvalidParam(
                "capture name must end with .png or .mp4".into(),
            ));
        }
        let path = self.root.join(name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(Error::Backend(format!(
                    "stat capture {}: {e}",
                    path.display()
                )))
            }
        };
        if !meta.file_type().is_file() {
            return Err(Error::InvalidParam(
                "capture name must refer to a regular file".into(),
            ));
        }
        std::fs::remove_file(&path)
            .map_err(|e| Error::Backend(format!("delete capture {}: {e}", path.display())))?;
        Ok(true)
    }
}

/// Create `dir` (and missing parents) with mode 0700 and enforce it on the
/// final directory even when it already existed.
fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| Error::Backend(format!("create captures dir {}: {e}", dir.display())))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::Backend(format!("set permissions on {}: {e}", dir.display())))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
        .map_err(|e| Error::Backend(format!("create captures dir {}: {e}", dir.display())))?;
    Ok(())
}

fn private_file(create_new: bool) -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Write a PNG at an explicit path (CLI `--out`) with 0600. Parent directories
/// are created normally; only the file is private.
pub fn write_png_path(path: &Path, frame: &Frame) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Error::Backend(format!("create directory {}: {e}", parent.display()))
            })?;
        }
    }
    let bytes = encode_png(frame)?;
    use std::io::Write;
    let mut file = private_file(false)
        .open(path)
        .map_err(|e| Error::Backend(format!("create {}: {e}", path.display())))?;
    file.write_all(&bytes)
        .map_err(|e| Error::Backend(format!("write {}: {e}", path.display())))?;
    Ok(())
}

fn validate_stem(stem: &str) -> Result<()> {
    if stem.is_empty()
        || stem.starts_with('.')
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains("..")
        || stem.contains('\0')
    {
        return Err(Error::InvalidParam(format!(
            "invalid capture file stem: {stem:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn frame(w: u32, h: u32) -> Frame {
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for (i, px) in rgb.iter_mut().enumerate() {
            *px = (i % 251) as u8;
        }
        Frame {
            rgb,
            width: w,
            height: h,
            captured_at: Instant::now(),
            timestamp: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("webcam-mcp-imageio-{tag}-{}", std::process::id()))
    }

    #[test]
    fn crop_frame_keeps_the_requested_pixels() {
        let mut f = frame(16, 16);
        // Paint a red pixel at the crop origin (2,3).
        let i = ((3 * 16 + 2) * 3) as usize;
        f.rgb[i..i + 3].copy_from_slice(&[255, 0, 0]);
        let c = crop_frame(
            &f,
            Some(Region {
                x: 2,
                y: 3,
                width: 8,
                height: 8,
            }),
        )
        .unwrap();
        assert_eq!((c.width, c.height), (8, 8));
        assert_eq!(&c.rgb[..3], &[255, 0, 0]);
        assert!(matches!(
            crop_frame(
                &f,
                Some(Region {
                    x: 12,
                    y: 12,
                    width: 8,
                    height: 8
                })
            ),
            Err(Error::InvalidParam(_))
        ));
    }

    #[test]
    fn stats_are_flat_for_flat_and_high_for_edges() {
        let mut flat = frame(32, 32);
        for px in flat.rgb.chunks_mut(3) {
            px.copy_from_slice(&[128, 128, 128]);
        }
        let s = frame_stats(&flat);
        assert!((s.mean_luma - 128.0).abs() < 0.1);
        assert!(s.sharpness < 0.001);

        let mut checker = frame(32, 32);
        for y in 0..32 {
            for x in 0..32 {
                let v = if (x / 2 + y / 2) % 2 == 0 { 0 } else { 255 };
                let i = ((y * 32 + x) * 3) as usize;
                checker.rgb[i..i + 3].copy_from_slice(&[v, v, v]);
            }
        }
        assert!(frame_stats(&checker).sharpness > 100.0);
    }

    #[test]
    fn png_roundtrip() {
        let f = frame(64, 48);
        let bytes = encode_png(&f).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (64, 48));
    }

    #[test]
    fn inline_downscales_to_1280() {
        let f = frame(1920, 1080);
        let (bytes, w) = encode_jpeg_inline(&f, 1280).unwrap();
        assert_eq!(w, 1280);
        assert_eq!(&bytes[..2], &[0xFF, 0xD8], "JPEG magic");
        let img = image::load_from_memory(&bytes).unwrap();
        assert_eq!((img.width(), img.height()), (1280, 720));
    }

    #[test]
    fn inline_never_upscales() {
        let f = frame(640, 480);
        let (_, w) = encode_jpeg_inline(&f, 1280).unwrap();
        assert_eq!(w, 640);
    }

    #[test]
    fn signature_and_diff_detect_a_change() {
        let flat = frame(32, 32);
        let mut changed = flat.clone();
        for px in changed.rgb.iter_mut() {
            *px = 255;
        }
        let a = signature(&flat, 16, 12);
        let b = signature(&changed, 16, 12);
        assert_eq!(a.len(), 16 * 12);
        assert!(signature_diff(&a, &a) < 1e-9);
        assert!(signature_diff(&a, &b) > 0.1);
    }

    #[test]
    fn list_and_delete_are_confined() {
        let dir = temp_dir("list");
        let _ = std::fs::remove_dir_all(&dir);
        let cd = CaptureDir::new(dir.clone()).unwrap();
        assert_eq!(cd.list(10).unwrap(), (Vec::new(), 0));
        let p = cd.write_png(&frame(8, 8), "one").unwrap();
        let (files, total) = cd.list(10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(files[0].name, p.file_name().unwrap().to_string_lossy());
        assert!(files[0].bytes > 0);
        assert!(cd.delete(&files[0].name).unwrap());
        assert!(!cd.delete(&files[0].name).unwrap());
        assert!(cd.delete("../evil.png").is_err());
        assert!(cd.delete("not-a-png.txt").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn video_paths_commit_and_list() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("video");
        let _ = std::fs::remove_dir_all(&dir);
        let cd = CaptureDir::new(dir.clone()).unwrap();
        let (tmp, _final_path) = cd.video_paths("clip").unwrap();
        assert!(tmp.ends_with("clip.partial.mp4"));
        // A stale partial from an interrupted recording is removed first.
        std::fs::write(&tmp, b"stale").unwrap();
        let (tmp, final_path) = cd.video_paths("clip").unwrap();
        assert!(!tmp.exists());
        std::fs::write(&tmp, b"mp4").unwrap();
        // Partial recordings never appear in the history.
        let (files, total) = cd.list(10).unwrap();
        assert_eq!(total, 0, "{files:?}");
        let p = cd.commit_video(&tmp, &final_path).unwrap();
        assert_eq!(p, final_path);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (files, total) = cd.list(10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(files[0].kind, MediaKind::Video);
        assert!(cd.delete(&files[0].name).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn video_path_for_rejects_traversal_and_symlinks() {
        let dir = temp_dir("video-path");
        let _ = std::fs::remove_dir_all(&dir);
        let cd = CaptureDir::new(dir.clone()).unwrap();
        let (tmp, final_path) = cd.video_paths("clip").unwrap();
        std::fs::write(&tmp, b"mp4").unwrap();
        cd.commit_video(&tmp, &final_path).unwrap();
        let name = final_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(cd.path_for(&name).unwrap().exists());
        assert!(cd.path_for("../clip.mp4").is_err());
        assert!(cd.path_for("clip.txt").is_err());
        let link = dir.join("link.mp4");
        std::os::unix::fs::symlink(&final_path, &link).unwrap();
        assert!(cd.path_for("link.mp4").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_dir_is_created_lazily_on_first_save() {
        let dir = temp_dir("lazy");
        let _ = std::fs::remove_dir_all(&dir);
        let cd = CaptureDir::new(dir.clone()).unwrap();
        assert!(!dir.exists(), "constructing CaptureDir must not touch disk");
        let p = cd.write_png(&frame(8, 8), "lazy").unwrap();
        assert!(p.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn capture_dir_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let _ = std::fs::remove_dir_all(&dir);
        let cd = CaptureDir::new(dir.clone()).unwrap();
        let p = cd.write_png(&frame(8, 8), "private").unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "captures dir must be 0700"
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600,
            "capture file must be 0600"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confinement_rejects_bad_stems_and_writes_good_ones() {
        let dir = temp_dir("confine");
        let cd = CaptureDir::new(dir.clone()).unwrap();
        let f = frame(8, 8);
        assert!(matches!(
            cd.write_png(&f, "../evil"),
            Err(Error::InvalidParam(_))
        ));
        assert!(matches!(
            cd.write_png(&f, "a/b"),
            Err(Error::InvalidParam(_))
        ));
        assert!(matches!(
            cd.write_png(&f, ".hidden"),
            Err(Error::InvalidParam(_))
        ));
        let p = cd.write_png(&f, "ok-stem").unwrap();
        assert!(p.starts_with(std::fs::canonicalize(&dir).unwrap()));
        assert!(p.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
