//! Crash recovery and Git-independent local history.

use crate::machine::Location;
use crate::persist::{private_dir, write_atomic};
use crate::sync::Base;
use crate::text::Format;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Everything needed to bring back a document with unsaved state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub key: String,
    pub location: Option<Location>,
    pub title: String,
    pub format: Format,
    pub syntax: Option<String>,
    /// What the user sees.
    pub text: String,
    /// The version on the machine that `text` derives from.
    pub base: Option<Base>,
    pub base_text: Option<String>,
    /// Text the user asked to save while the machine was unreachable. Kept
    /// apart from `text`, which may contain later edits they did not save.
    pub pending_save: Option<String>,
}

pub struct Recovery {
    dir: PathBuf,
}

impl Recovery {
    pub fn new(state: &Path) -> std::io::Result<Self> {
        let dir = state.join("recovery");
        private_dir(&dir)?;
        Ok(Self { dir })
    }
    fn file(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }
    pub fn store(&self, s: &Snapshot) -> std::io::Result<()> {
        write_atomic(&self.file(&s.key), &serde_json::to_vec(s)?)
    }
    pub fn clear(&self, key: &str) {
        let _ = std::fs::remove_file(self.file(key));
    }
    pub fn load(&self, key: &str) -> Option<Snapshot> {
        serde_json::from_slice(&std::fs::read(self.file(key)).ok()?).ok()
    }
    pub fn all(&self) -> Vec<Snapshot> {
        let mut v: Vec<Snapshot> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        v.sort_by(|a, b| a.key.cmp(&b.key));
        v
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub path: PathBuf,
    pub time: SystemTime,
    pub label: String,
    pub size: u64,
}

pub struct History {
    dir: PathBuf,
    max_versions: usize,
    max_age: Duration,
}

impl History {
    pub fn new(state: &Path, max_versions: usize, days: u64) -> std::io::Result<Self> {
        let dir = state.join("history");
        private_dir(&dir)?;
        Ok(Self { dir, max_versions, max_age: Duration::from_secs(days * 86400) })
    }

    fn folder(&self, l: &Location) -> PathBuf {
        let h = Sha256::digest(format!("{}\0{}", l.machine, l.path));
        self.dir.join(h.iter().take(16).map(|b| format!("{b:02x}")).collect::<String>())
    }

    /// Records a version unless it equals the latest one. `label` is a word
    /// such as "saved" or "replaced".
    pub fn record(&self, l: &Location, data: &[u8], label: &str) -> std::io::Result<()> {
        let dir = self.folder(l);
        private_dir(&dir)?;
        let v = self.versions(l);
        if let Some(last) = v.first()
            && last.size == data.len() as u64 && std::fs::read(&last.path).is_ok_and(|d| d == data) {
                return Ok(());
            }
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        write_atomic(&dir.join(format!("{ms:015}-{label}")), data)?;
        let now = SystemTime::now();
        for (i, old) in v.iter().enumerate() {
            let expired = now.duration_since(old.time).is_ok_and(|a| a > self.max_age);
            if i + 1 >= self.max_versions || expired {
                let _ = std::fs::remove_file(&old.path);
            }
        }
        Ok(())
    }

    /// Newest first.
    pub fn versions(&self, l: &Location) -> Vec<Version> {
        let mut v: Vec<Version> = std::fs::read_dir(self.folder(l))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let (ms, label) = name.split_once('-')?;
                Some(Version {
                    path: e.path(),
                    time: UNIX_EPOCH + Duration::from_millis(ms.parse().ok()?),
                    label: label.into(),
                    size: e.metadata().ok()?.len(),
                })
            })
            .collect();
        v.sort_by(|a, b| b.path.cmp(&a.path));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_deduplicates_and_prunes() {
        let d = tempfile::tempdir().unwrap();
        let h = History::new(d.path(), 3, 30).unwrap();
        let l = Location::local("/x");
        for t in ["a", "a", "b", "c", "d"] {
            h.record(&l, t.as_bytes(), "saved").unwrap();
            std::thread::sleep(Duration::from_millis(3));
        }
        let v: Vec<_> = h.versions(&l).iter().map(|v| std::fs::read_to_string(&v.path).unwrap()).collect();
        assert_eq!(v, ["d", "c", "b"]);
        assert!(h.versions(&Location::new(crate::MachineId("srv".into()), "/x")).is_empty());
    }

    #[test]
    fn recovery_round_trip_is_private() {
        let d = tempfile::tempdir().unwrap();
        let r = Recovery::new(d.path()).unwrap();
        let s = Snapshot { key: "k".into(), location: None, title: "untitled".into(), format: Format::unix(), syntax: None,
            text: "later".into(), base: None, base_text: None, pending_save: Some("earlier".into()) };
        r.store(&s).unwrap();
        assert_eq!(r.all(), [s]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(m(d.path().join("recovery")), 0o700);
            assert_eq!(m(d.path().join("recovery/k.json")), 0o600);
        }
        r.clear("k");
        assert!(r.all().is_empty());
    }
}
