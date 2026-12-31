//! Crash recovery and Git-independent local history.

use crate::machine::{FsError, FsResult, Location, Machine, MachineId};
use crate::persist::{private_dir, write_atomic, write_atomic_with};
use crate::sync::{Base, hash};
use crate::text::{self, Format};
use parking_lot::Mutex;
use ropey::Rope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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
    #[serde(with = "text::rope")]
    pub text: Rope,
    /// The version on the machine that `text` derives from.
    pub base: Option<Base>,
    #[serde(default, with = "text::rope::option")]
    pub base_text: Option<Rope>,
    /// Text the user asked to save while the machine was unreachable. Kept
    /// apart from `text`, which may contain later edits they did not save.
    #[serde(default, with = "text::rope::option")]
    pub pending_save: Option<Rope>,
}

/// Files with unsaved text. Writers run in the background and may finish in
/// any order, so each change carries a ticket taken when it was decided on:
/// once a newer one has been applied to a document, older ones do nothing.
pub struct Recovery {
    dir: PathBuf,
    next: AtomicU64,
    /// The newest ticket applied by document, held while its file changes.
    applied: Mutex<HashMap<String, u64>>,
    /// Files to be removed, in case the background does not get to it.
    leaving: Mutex<HashSet<String>>,
}

impl Recovery {
    pub fn new(state: &Path) -> std::io::Result<Self> {
        let dir = state.join("recovery");
        private_dir(&dir)?;
        Ok(Self { dir, next: AtomicU64::new(1), applied: Mutex::default(), leaving: Mutex::default() })
    }
    fn file(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.json"))
    }
    /// To be taken where the change is decided on, not where it is carried out.
    pub fn ticket(&self) -> u64 { self.next.fetch_add(1, Ordering::SeqCst) }
    fn change(&self, ticket: u64, key: &str, f: impl FnOnce(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
        let mut a = self.applied.lock();
        if a.get(key).is_some_and(|n| *n > ticket) { return Ok(()); }
        f(&self.file(key))?;
        a.insert(key.into(), ticket);
        Ok(())
    }
    pub fn store(&self, ticket: u64, s: &Snapshot) -> std::io::Result<()> {
        self.change(ticket, &s.key, |p| write_atomic_with(p, |w| Ok(serde_json::to_writer(w, s)?)))
    }
    pub fn clear(&self, ticket: u64, key: &str) -> std::io::Result<()> {
        let r = self.change(ticket, key, |p| match std::fs::remove_file(p) { Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e), _ => Ok(()) });
        if r.is_ok() { self.leaving.lock().remove(key); }
        r
    }
    /// Notes that a file is to go, for `finish`. The caller removes it soon.
    pub fn leave(&self, key: &str) { self.leaving.lock().insert(key.into()); }
    /// Does at the end of the program what the background did not get to.
    pub fn finish(&self) {
        let all = std::mem::take(&mut *self.leaving.lock());
        for k in all { if let Err(e) = self.clear(self.ticket(), &k) { log::warn!("cannot remove recovery data: {e}"); } }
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
        Ok(Self { dir, max_versions: max_versions.max(1), max_age: Duration::from_secs(days * 86400) })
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
            && last.size == data.len() as u64 && same(&last.path, data) {
                return Ok(());
            }
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        write_atomic(&dir.join(format!("{ms:015}-{label}")), data)?;
        self.prune(v, self.max_versions - 1);
        Ok(())
    }

    fn prune(&self, v: Vec<Version>, keep: usize) {
        let now = SystemTime::now();
        for (i, old) in v.iter().enumerate() {
            let expired = now.duration_since(old.time).is_ok_and(|a| a > self.max_age);
            if i >= keep || expired { let _ = std::fs::remove_file(&old.path); }
        }
    }

    /// Removes the old versions of all files, also of those never saved again.
    pub fn clean(&self) {
        for d in std::fs::read_dir(&self.dir).into_iter().flatten().flatten().filter(|d| d.file_type().is_ok_and(|t| t.is_dir())) {
            self.prune(Self::inside(&d.path()), self.max_versions);
            // Succeeds only for empty ones.
            let _ = std::fs::remove_dir(d.path());
        }
    }

    /// Forgets everything.
    pub fn wipe(&self) -> std::io::Result<()> {
        for d in std::fs::read_dir(&self.dir)? {
            let d = d?;
            if d.file_type()?.is_dir() { std::fs::remove_dir_all(d.path())?; } else { std::fs::remove_file(d.path())?; }
        }
        Ok(())
    }

    /// Newest first.
    pub fn versions(&self, l: &Location) -> Vec<Version> { Self::inside(&self.folder(l)) }

    fn inside(dir: &Path) -> Vec<Version> {
        let mut v: Vec<Version> = std::fs::read_dir(dir)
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

/// Compares without reading all of the file into memory.
fn same(p: &Path, mut data: &[u8]) -> bool {
    let Ok(mut f) = std::fs::File::open(p) else { return false };
    let mut b = vec![0; 64 << 10];
    loop {
        match f.read(&mut b) {
            Ok(0) => return data.is_empty(),
            Ok(n) if data.starts_with(&b[..n]) => data = &data[n..],
            _ => return false,
        }
    }
}

/// What a save leaves behind on this computer.
pub struct Keep {
    pub location: Location,
    /// Where replaced versions go, unless none are to be kept.
    pub history: Option<Arc<History>>,
    /// Without a copy in the history, nothing is replaced. Otherwise that is
    /// only reported, as saving matters more.
    pub strict: bool,
    pub rescue: Arc<Rescue>,
}

impl Keep {
    /// Records the bytes that are about to be replaced.
    pub(crate) async fn previous(&self, data: Vec<u8>) -> FsResult<()> {
        let Some(h) = self.history.clone() else { return Ok(()) };
        let l = self.location.clone();
        let r = tokio::task::spawn_blocking(move || h.record(&l, &data, "previous")).await.map_err(std::io::Error::other).and_then(|r| r);
        match r {
            Ok(()) => Ok(()),
            Err(e) if self.strict => Err(FsError::Other(format!("its previous version could not be kept in local history ({e}), so it was not changed"))),
            Err(e) => { self.rescue.notice(format!("The previous version of {} could not be kept in local history: {e}", self.location.name())); Ok(()) }
        }
    }
}

/// Copies of files for the time in which they are rewritten in place. One that
/// is still here afterwards belongs to a write that did not succeed.
pub struct Rescue {
    dir: PathBuf,
    notices: Mutex<Vec<String>>,
    /// Temporary files that could not be removed yet.
    litter: Mutex<Vec<(MachineId, String)>>,
}

pub struct Copy { dir: PathBuf, file: PathBuf, of: Arc<Rescue> }

impl Rescue {
    pub fn new(state: &Path) -> std::io::Result<Arc<Self>> {
        let dir = state.join("rescue");
        private_dir(&dir)?;
        Ok(Arc::new(Self { dir, notices: Mutex::default(), litter: Mutex::default() }))
    }

    /// Writes the copy and reads it again.
    pub async fn keep(self: &Arc<Self>, l: &Location, data: Arc<Vec<u8>>) -> std::io::Result<Copy> {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let dir = self.dir.join(format!("{ms:015}-{:08x}", rand::random::<u32>()));
        let name: String = l.name().chars().map(|c| if c.is_alphanumeric() || "-_. ".contains(c) { c } else { '_' }).take(80).collect();
        let name = name.trim_matches([' ', '.']);
        let copy = Copy { file: dir.join(format!("content-{}", if name.is_empty() { "file" } else { name })), dir, of: self.clone() };
        let (place, d, f) = (l.clone(), copy.dir.clone(), copy.file.clone());
        let r = tokio::task::spawn_blocking(move || {
            private_dir(&d)?;
            write_atomic(&d.join("place.json"), &serde_json::to_vec(&place)?)?;
            write_atomic(&f, &data)?;
            if hash(&std::fs::read(&f)?) == hash(&data) { Ok(()) } else { Err(std::io::Error::other("the copy differs from the original")) }
        }).await.map_err(std::io::Error::other).and_then(|r| r);
        if let Err(e) = r { copy.done(); return Err(e); }
        Ok(copy)
    }

    /// Copies left by a run of the program that ended while writing. Each is
    /// told only once.
    pub fn left(&self) -> Vec<(Location, PathBuf)> {
        let mut v = Vec::new();
        for d in std::fs::read_dir(&self.dir).into_iter().flatten().flatten().map(|d| d.path()) {
            let Some(l) = std::fs::read(d.join("place.json")).ok().and_then(|b| serde_json::from_slice::<Location>(&b).ok()) else { continue };
            let Some(f) = std::fs::read_dir(&d).into_iter().flatten().flatten().map(|f| f.path()).find(|f| f.file_name().is_some_and(|n| n.to_string_lossy().starts_with("content-"))) else { continue };
            if d.join("told").exists() { continue; }
            let _ = std::fs::write(d.join("told"), "");
            v.push((l, f));
        }
        v
    }
    /// What the user should know about saves that did not go as usual.
    pub fn notices(&self) -> Vec<String> { std::mem::take(&mut self.notices.lock()) }
    fn notice(&self, s: String) { self.notices.lock().push(s); }
    pub(crate) fn litter(&self, m: &MachineId, path: &str) { self.litter.lock().push((m.clone(), path.into())); }
    /// Removes temporary files that an interruption left on this machine.
    pub(crate) async fn sweep(&self, m: &dyn Machine) {
        let mine: Vec<_> = { let mut l = self.litter.lock(); let (a, b) = l.drain(..).partition(|x| x.0 == *m.id()); *l = b; a };
        for (id, p) in mine { if !matches!(m.remove_file(&p).await, Ok(()) | Err(FsError::NotFound)) { self.litter.lock().push((id, p)); } }
    }
}

impl Copy {
    /// The write succeeded, or changed nothing.
    pub(crate) fn done(self) { let _ = std::fs::remove_dir_all(&self.dir); }
    pub(crate) fn leave(self, why: &str) {
        let _ = std::fs::write(self.dir.join("told"), "");
        self.of.notice(format!("{why} Its previous content is kept in {}", self.file.display()));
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
    fn old_versions_go_even_if_the_file_is_never_saved_again() {
        let d = tempfile::tempdir().unwrap();
        let h = History::new(d.path(), 3, 30).unwrap();
        let (gone, kept) = (Location::local("/gone"), Location::local("/kept"));
        for l in [&gone, &kept] { h.record(l, b"new", "saved").unwrap(); }
        let old = |l: &Location, days: u64| {
            let ms = (SystemTime::now() - Duration::from_secs(days * 86400)).duration_since(UNIX_EPOCH).unwrap().as_millis();
            std::fs::write(h.folder(l).join(format!("{ms:015}-saved")), "old").unwrap();
        };
        old(&kept, 31);
        old(&kept, 29);
        std::fs::remove_file(&h.versions(&gone)[0].path).unwrap();
        old(&gone, 400);
        std::fs::write(d.path().join("history/note"), "not ours").unwrap();
        std::fs::write(h.folder(&kept).join("note"), "not ours").unwrap();
        h.clean();
        assert_eq!(h.versions(&kept).len(), 2);
        assert!(!h.folder(&gone).exists() && d.path().join("history/note").exists() && h.folder(&kept).join("note").exists());
    }

    #[test]
    fn recovery_round_trip_is_private() {
        let d = tempfile::tempdir().unwrap();
        let r = Recovery::new(d.path()).unwrap();
        let s = Snapshot { key: "k".into(), location: None, title: "untitled".into(), format: Format::unix(), syntax: None,
            text: "later \"x\"\n".into(), base: None, base_text: None, pending_save: Some("earlier".into()) };
        r.store(r.ticket(), &s).unwrap();
        assert_eq!(r.all(), [s]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(m(d.path().join("recovery")), 0o700);
            assert_eq!(m(d.path().join("recovery/k.json")), 0o600);
        }
        r.clear(r.ticket(), "k").unwrap();
        assert!(r.all().is_empty());
        // Files of earlier versions, whose texts were plain strings, stay readable.
        let old = r#"{"key":"o","location":null,"title":"t","format":{"encoding":"UTF-8","bom":false,"eol":"Lf"},"syntax":null,"text":"a\nb","base":null,"base_text":"a","pending_save":null}"#;
        std::fs::write(d.path().join("recovery/o.json"), old).unwrap();
        assert_eq!(r.load("o").map(|s| (s.text.to_string(), s.base_text.unwrap().to_string())), Some(("a\nb".into(), "a".into())));
        assert_eq!(serde_json::to_string(&r.load("o").unwrap()).unwrap(), old);
    }

    #[test]
    fn late_writers_of_recovery_files_change_nothing() {
        let d = tempfile::tempdir().unwrap();
        let r = Recovery::new(d.path()).unwrap();
        let s = |t: &str| Snapshot { key: "k".into(), location: None, title: "t".into(), format: Format::unix(), syntax: None, text: t.into(), base: None, base_text: None, pending_save: None };
        let now = || r.load("k").map(|s| s.text.to_string());
        let (a, b, c, e) = (r.ticket(), r.ticket(), r.ticket(), r.ticket());
        r.store(b, &s("second")).unwrap();
        r.store(a, &s("first")).unwrap();
        assert_eq!(now().as_deref(), Some("second"));
        r.clear(e, "k").unwrap();
        r.store(c, &s("third")).unwrap();
        assert_eq!(now(), None, "a saved document does not come back");
        // Text written after that does count, and an old removal does not take it.
        let (f, g) = (r.ticket(), r.ticket());
        r.store(g, &s("new")).unwrap();
        r.clear(f, "k").unwrap();
        assert_eq!(now().as_deref(), Some("new"));
        // A failed write is not taken for a successful one.
        let (h, i) = (r.ticket(), r.ticket());
        std::fs::remove_dir_all(d.path().join("recovery")).unwrap();
        std::fs::write(d.path().join("recovery"), "in the way").unwrap();
        assert!(r.store(i, &s("newer")).is_err());
        std::fs::remove_file(d.path().join("recovery")).unwrap();
        r.store(h, &s("still newer than nothing")).unwrap();
        assert!(now().is_some());
        r.leave("k");
        r.finish();
        assert_eq!(now(), None);
    }

    #[tokio::test]
    async fn copies_that_stay_are_told_once() {
        let d = tempfile::tempdir().unwrap();
        let r = Rescue::new(d.path()).unwrap();
        let l = Location::new(MachineId("srv".into()), "/etc/we\u{202e}ird: name");
        r.keep(&l, Arc::new(b"one".to_vec())).await.unwrap().done();
        assert!(r.left().is_empty());
        // As if the program had ended here.
        drop(r.keep(&l, Arc::new(b"two".to_vec())).await.unwrap());
        let r = Rescue::new(d.path()).unwrap();
        let v = r.left();
        assert_eq!((v.len(), &v[0].0, std::fs::read(&v[0].1).unwrap()), (1, &l, b"two".to_vec()));
        assert!(r.left().is_empty());
    }
}
