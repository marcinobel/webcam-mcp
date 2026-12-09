//! Image encode/downscale (plan §3, §6, §12).
//!
//! - Full-res file: PNG (lossless default) into the captures dir.
//! - Inline: JPEG q≈85, downscaled to `max_inline_width` with the **triangle**
//!   resize filter; never upscales.
//! - Encoding happens outside any registry lock (plan §6).

use crate::backend::{Error, Frame, Result};
use image::ImageEncoder;
use std::path::{Path, PathBuf};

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

    pub fn root(&self) -> &Path {
        &self.root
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
