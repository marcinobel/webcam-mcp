//! Persisted per-camera settings profiles (plan §3 `profiles.rs`, §5/§6).
//!
//! `profiles.json` in the config dir: registry name → backend id, unique id
//! (when available), pinned format, persisted control values (applied values
//! only — never rejected ones). Re-applied on open; survives reboot/replug
//! (P2 acceptance: name→unique-id rebind where available, else name+profile).

use crate::backend::{ControlValue, Error, FormatRequest, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PROFILES_FILE: &str = "profiles.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Profiles {
    #[serde(default)]
    pub cameras: Vec<Profile>,
}

/// One camera's persisted identity binding and settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    /// Registry name (slug, unique within the file) — the stable handle agents use.
    pub name: String,
    pub backend: String,
    pub unique_string: Option<String>,
    /// Last observed backend index (weak binding — index drift is expected).
    pub last_index: Option<u32>,
    pub human_name: String,
    /// User-assigned semantic label ("door", "desk", ...).
    #[serde(default)]
    pub label: Option<String>,
    /// Pinned format re-applied on open (plan §6 persist semantics).
    #[serde(default)]
    pub format: Option<FormatRequest>,
    /// Persisted control values — applied values only, never rejected ones.
    #[serde(default)]
    pub controls: BTreeMap<String, ControlValue>,
}

impl Profiles {
    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join(PROFILES_FILE)
    }

    /// Load; a missing or unreadable file yields an empty profile set (never fatal —
    /// the server must start on a fresh machine and survive a corrupt file).
    pub fn load(dir: &Path) -> Self {
        let path = Self::path_in(dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "profiles.json unreadable; starting fresh");
                    Profiles::default()
                }
            },
            Err(_) => Profiles::default(),
        }
    }

    /// Atomic save (tmp + rename) so a crash mid-write cannot corrupt the file.
    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Backend(format!("create config dir {}: {e}", dir.display())))?;
        let path = Self::path_in(dir);
        let tmp = path.with_file_name(format!(
            "{}.{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Backend(format!("serialize profiles: {e}")))?;
        // `create_new` refuses to follow a pre-existing symlink at the temp path.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Error::Backend(format!("create {}: {e}", tmp.display())))?;
        use std::io::Write;
        file.write_all(text.as_bytes())
            .map_err(|e| Error::Backend(format!("write {}: {e}", tmp.display())))?;
        drop(file);
        std::fs::rename(&tmp, &path)
            .map_err(|e| Error::Backend(format!("rename {}: {e}", path.display())))?;
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&Profile> {
        self.cameras
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Profile> {
        self.cameras
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    /// Insert or replace by name.
    pub fn upsert(&mut self, profile: Profile) {
        match self.cameras.iter_mut().find(|p| p.name == profile.name) {
            Some(slot) => *slot = profile,
            None => self.cameras.push(profile),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("webcam-mcp-profiles-{tag}-{}", std::process::id()))
    }

    #[test]
    fn roundtrip() {
        let dir = temp_dir("roundtrip");
        let mut p = Profiles::default();
        p.upsert(Profile {
            name: "emeet-smartcam-s600".into(),
            backend: "mock-avf".into(),
            unique_string: Some("s600-1".into()),
            last_index: Some(1),
            human_name: "EMEET SmartCam S600".into(),
            label: Some("desk".into()),
            format: Some(FormatRequest {
                width: Some(1920),
                height: Some(1080),
                fps: Some(30.0),
                fourcc: Some("MJPG".into()),
            }),
            controls: [("brightness".to_string(), ControlValue::Int(70))]
                .into_iter()
                .collect(),
        });
        p.save(&dir).unwrap();
        let loaded = Profiles::load(&dir);
        let prof = loaded.get("emeet-smartcam-s600").unwrap();
        assert_eq!(
            prof.controls.get("brightness"),
            Some(&ControlValue::Int(70))
        );
        assert_eq!(prof.format.as_ref().unwrap().width, Some(1920));
        assert_eq!(prof.label.as_deref(), Some("desk"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_and_corrupt_are_not_fatal() {
        let dir = temp_dir("corrupt");
        assert!(Profiles::load(&dir).cameras.is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(Profiles::path_in(&dir), b"{ not json").unwrap();
        assert!(Profiles::load(&dir).cameras.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_replaces_by_name() {
        let mut p = Profiles::default();
        let mk = |v: i64| Profile {
            name: "cam".into(),
            backend: "b".into(),
            unique_string: None,
            last_index: None,
            human_name: "Cam".into(),
            label: None,
            format: None,
            controls: [("brightness".to_string(), ControlValue::Int(v))]
                .into_iter()
                .collect(),
        };
        p.upsert(mk(10));
        p.upsert(mk(20));
        assert_eq!(p.cameras.len(), 1);
        assert_eq!(
            p.get("cam").unwrap().controls.get("brightness"),
            Some(&ControlValue::Int(20))
        );
    }
}
