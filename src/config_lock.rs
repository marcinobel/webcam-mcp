//! Advisory config-directory lock (plan §2.5).
//!
//! Two processes sharing one profile/captures directory would race on
//! `profiles.json` and camera ownership. Hold an exclusive `flock` for the
//! process lifetime. A read-only directory cannot host the lock file; that is
//! not fatal for read-only tools, so the lock is skipped with a warning.

use crate::backend::{Error, Result};
use std::fs::{File, OpenOptions};
use std::path::Path;

#[derive(Debug)]
pub struct ConfigLock {
    _file: Option<File>,
}

impl ConfigLock {
    pub fn acquire(config_dir: &Path) -> Result<Self> {
        if let Err(e) = std::fs::create_dir_all(config_dir) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                tracing::warn!(
                    dir = %config_dir.display(),
                    "config dir is not writable; running without an advisory lock"
                );
                return Ok(Self { _file: None });
            }
            return Err(Error::Backend(format!(
                "create config dir {}: {e}",
                config_dir.display()
            )));
        }

        let path = config_dir.join(".lock");
        let file = match OpenOptions::new()
            .create(true)
            // The lock lives on the open file description; its contents are
            // irrelevant, so never truncate a file another process may hold.
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                tracing::warn!(
                    path = %path.display(),
                    "config lock is not writable; running without an advisory lock"
                );
                return Ok(Self { _file: None });
            }
            Err(e) => {
                return Err(Error::Backend(format!(
                    "open config lock {}: {e}",
                    path.display()
                )))
            }
        };

        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return Err(Error::ConfigInUse(config_dir.display().to_string()));
            }
        }
        Ok(Self { _file: Some(file) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("webcam-mcp-lock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[cfg(unix)]
    #[test]
    fn a_second_process_cannot_share_the_config_dir() {
        let dir = temp_dir("exclusive");
        let _first = ConfigLock::acquire(&dir).expect("first lock");
        let err = ConfigLock::acquire(&dir).expect_err("second lock must fail");
        assert_eq!(err.code(), "config_in_use");
    }

    #[test]
    fn read_only_dir_still_starts_without_a_lock() {
        let dir = temp_dir("readonly");
        std::fs::create_dir_all(&dir).unwrap();
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        let original = perms.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o555);
            std::fs::set_permissions(&dir, perms).unwrap();
        }
        let result = ConfigLock::acquire(&dir);
        std::fs::set_permissions(&dir, original).unwrap();
        // Root may still create the lock; either way startup must proceed.
        assert!(result.is_ok(), "a read-only dir must not fail startup");
    }
}
