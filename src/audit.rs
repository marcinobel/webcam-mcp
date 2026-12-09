//! Append-only JSONL audit log (plan §3.3).
//!
//! One line per capture: timestamp, tool, camera, saved path, inline width.
//! Never image content. The file lives next to the captures directory and is
//! created 0600 on Unix. Appending is best effort: a read-only config dir must
//! not fail the capture (the same rule as the config lock and captures dir).

use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;

pub struct AuditLog {
    path: PathBuf,
}

#[derive(Serialize)]
pub struct CaptureAudit<'a> {
    pub timestamp: String,
    pub tool: &'a str,
    pub camera: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<&'a str>,
    /// Inline JPEG width; 0 when the client asked for metadata only.
    pub inline_width: u32,
}

impl AuditLog {
    pub fn new(config_dir: PathBuf) -> Self {
        Self {
            path: config_dir.join("audit.jsonl"),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn append(&self, record: &CaptureAudit<'_>) {
        if let Some(parent) = self.path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    path = %parent.display(),
                    error = %e,
                    "audit log directory is not writable"
                );
                return;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(mut file) = opts.open(&self.path) else {
            tracing::warn!(path = %self.path.display(), "audit log is not writable");
            return;
        };
        match serde_json::to_string(record) {
            Ok(line) => {
                if let Err(e) = writeln!(file, "{line}") {
                    tracing::warn!(path = %self.path.display(), error = %e, "audit log write failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "audit record does not serialize"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_one_json_line_per_capture() {
        let dir = std::env::temp_dir().join(format!("webcam-mcp-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = AuditLog::new(dir.clone());
        log.append(&CaptureAudit {
            timestamp: "2026-12-09T00:00:00Z".into(),
            tool: "capture_photo",
            camera: "cam",
            file_path: Some("/tmp/cam.png"),
            inline_width: 1280,
        });
        log.append(&CaptureAudit {
            timestamp: "2026-12-09T00:00:01Z".into(),
            tool: "capture_photo",
            camera: "cam",
            file_path: None,
            inline_width: 0,
        });
        let text = std::fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["camera"], "cam");
        assert_eq!(first["inline_width"], 1280);
        assert_eq!(first["file_path"], "/tmp/cam.png");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert!(second.get("file_path").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(log.path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
