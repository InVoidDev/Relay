//! An open document and its relationship with the file it came from.
//!
//! The state machine here decides what happens after saves, disconnections
//! and external changes. It performs no I/O itself.

use crate::buffer::Buffer;
use crate::machine::{FsError, FsResult, Location};
use crate::recovery::Snapshot;
use crate::sync::{Base, Expect, Loaded, Saved, hash};
use crate::text::{self, Format, TextError};

/// Content the user asked to save that has not reached the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub text: String,
    pub rev: u64,
}

/// Both sides changed. Resolved in the merge editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub remote_text: String,
    pub remote: Base,
}

pub struct Document {
    /// Stable identity for recovery files.
    pub key: String,
    pub location: Option<Location>,
    pub title: String,
    pub buffer: Buffer,
    pub format: Format,
    pub syntax: String,
    pub base: Option<Base>,
    pub base_text: String,
    pub pending: Option<Pending>,
    pub conflict: Option<Conflict>,
    /// The file disappeared from its machine.
    pub missing: bool,
    pub saving: bool,
}

/// A save in flight.
#[derive(Clone, Debug)]
pub struct SaveJob {
    pub location: Location,
    pub expect: Expect,
    pub data: Vec<u8>,
    pub text: String,
    pub rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Saved,
    /// Kept locally until the machine is reachable again.
    Deferred,
    Conflict,
    Missing,
    Exists,
    Failed(String),
}

/// What to do after comparing with the file on the machine.
#[derive(Debug)]
pub enum Reconcile {
    Unchanged,
    /// Nothing changed remotely and a save is waiting: perform it.
    Save(Box<SaveJob>),
    Refreshed,
    Conflict,
    Missing,
}

impl Document {
    pub fn untitled(n: usize) -> Self {
        Self {
            key: crate::vault::new_id(), location: None, title: if n <= 1 { "untitled".into() } else { format!("untitled {n}") },
            buffer: Buffer::new(""), format: Format::default(), syntax: "Plain Text".into(), base: None, base_text: String::new(),
            pending: None, conflict: None, missing: false, saving: false,
        }
    }

    pub fn from_loaded(location: Location, l: Loaded, encoding: Option<&str>) -> Result<Self, TextError> {
        let (t, format) = text::decode(&l.data, encoding)?;
        let syntax = crate::highlight::detect(location.name(), t.lines().next().unwrap_or("")).name.clone();
        Ok(Self {
            title: location.name().to_owned(), buffer: Buffer::new(&t), format, syntax,
            base: Some(l.base), base_text: t, location: Some(location), ..Self::untitled(1)
        })
    }

    /// A document for a file that does not exist yet, as with `relay new.txt`.
    pub fn for_new_file(location: Location) -> Self {
        let syntax = crate::highlight::detect(location.name(), "").name.clone();
        Self { title: location.name().to_owned(), location: Some(location), syntax, format: Format::unix(), ..Self::untitled(1) }
    }

    /// Has content that is not on the machine yet.
    pub fn dirty(&self) -> bool {
        self.buffer.modified() || self.pending.is_some() || self.missing || self.conflict.is_some()
    }

    fn job(&self, location: Location, expect: Expect, text: String, rev: u64) -> Result<SaveJob, TextError> {
        Ok(SaveJob { data: text::encode(&text, &self.format)?, location, expect, text, rev })
    }

    fn expect(&self) -> Expect {
        match &self.base {
            Some(b) if !self.missing => Expect::Version(b.hash, b.stat.size),
            _ => Expect::Absent,
        }
    }

    /// Prepares saving the current text to its own location.
    pub fn save(&mut self) -> Option<Result<SaveJob, TextError>> {
        let l = self.location.clone()?;
        let r = self.job(l, self.expect(), self.buffer.text(), self.buffer.revision());
        self.saving = r.is_ok();
        Some(r)
    }

    /// `replace` is the version the user agreed to overwrite, if any.
    pub fn save_as(&mut self, location: Location, replace: Option<Base>) -> Result<SaveJob, TextError> {
        let expect = replace.map_or(Expect::Absent, |b| Expect::Version(b.hash, b.stat.size));
        let r = self.job(location, expect, self.buffer.text(), self.buffer.revision());
        self.saving = r.is_ok();
        r
    }

    pub fn finish_save(&mut self, job: SaveJob, result: FsResult<Saved>) -> Outcome {
        self.saving = false;
        match result {
            Ok(Saved::Ok(base)) => {
                if self.location.as_ref() != Some(&job.location) {
                    self.title = job.location.name().to_owned();
                    let first = job.text.lines().next().unwrap_or("");
                    self.syntax = crate::highlight::detect(job.location.name(), first).name.clone();
                    self.location = Some(job.location);
                }
                self.base = Some(base);
                self.base_text = job.text;
                self.buffer.mark_saved(job.rev);
                self.pending = None;
                self.conflict = None;
                self.missing = false;
                Outcome::Saved
            }
            Ok(Saved::Conflict(l)) => {
                self.pending = Some(Pending { text: job.text, rev: job.rev });
                self.set_conflict(l)
            }
            Ok(Saved::Deleted) => {
                self.missing = true;
                Outcome::Missing
            }
            Ok(Saved::Exists) => Outcome::Exists,
            Err(FsError::Disconnected) if self.location.as_ref() == Some(&job.location) => {
                self.pending = Some(Pending { text: job.text, rev: job.rev });
                Outcome::Deferred
            }
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }

    fn set_conflict(&mut self, l: Loaded) -> Outcome {
        match text::decode(&l.data, Some(&self.format.encoding)).or_else(|_| text::decode(&l.data, None)) {
            Ok((remote_text, _)) => {
                self.conflict = Some(Conflict { remote_text, remote: l.base });
                Outcome::Conflict
            }
            Err(e) => Outcome::Failed(format!("the file was replaced by something that cannot be merged ({e})")),
        }
    }

    /// Compares with the version now on the machine, after a reconnection or
    /// when an external change was noticed.
    pub fn reconcile(&mut self, current: FsResult<Loaded>) -> Reconcile {
        if self.saving { return Reconcile::Unchanged; }
        let l = match current {
            Ok(l) => l,
            Err(FsError::NotFound) => {
                if self.base.is_none() || self.missing { return Reconcile::Unchanged; }
                self.missing = true;
                return Reconcile::Missing;
            }
            Err(_) => return Reconcile::Unchanged,
        };
        let known = self.base.as_ref().map(|b| b.hash);
        if known == Some(l.base.hash) {
            self.missing = false;
            self.base = Some(l.base);
            if self.conflict.take().is_some() && self.pending.is_none() { return Reconcile::Unchanged; }
            if let (Some(p), Some(loc)) = (self.pending.clone(), self.location.clone())
                && let Ok(j) = self.job(loc, self.expect(), p.text, p.rev) {
                    self.saving = true;
                    return Reconcile::Save(Box::new(j));
                }
            return Reconcile::Unchanged;
        }
        // The pending text may have arrived just before the connection broke.
        if let Some(p) = &self.pending
            && text::encode(&p.text, &self.format).is_ok_and(|d| hash(&d) == l.base.hash) {
                let p = self.pending.take().unwrap();
                self.base = Some(l.base);
                self.base_text = p.text;
                self.buffer.mark_saved(p.rev);
                self.conflict = None;
                return Reconcile::Unchanged;
            }
        if self.dirty() && !(self.missing && !self.buffer.modified() && self.pending.is_none()) {
            if self.conflict.as_ref().is_some_and(|c| c.remote.hash == l.base.hash) { return Reconcile::Unchanged; }
            return match self.set_conflict(l) {
                Outcome::Conflict => Reconcile::Conflict,
                _ => Reconcile::Unchanged,
            };
        }
        match text::decode(&l.data, Some(&self.format.encoding)).or_else(|_| text::decode(&l.data, None)) {
            Ok((t, f)) => {
                self.missing = false;
                self.buffer.set_text(&t);
                self.buffer.mark_saved(self.buffer.revision());
                self.format = f;
                self.base = Some(l.base);
                self.base_text = t;
                Reconcile::Refreshed
            }
            Err(_) => Reconcile::Unchanged,
        }
    }

    /// Adopts a confirmed merge result and prepares saving it over exactly
    /// the remote version that was merged.
    pub fn resolve(&mut self, result: &str) -> Option<Result<SaveJob, TextError>> {
        let c = self.conflict.take()?;
        self.buffer.set_text(result);
        self.buffer.mark_unsaved();
        self.base = Some(c.remote);
        self.base_text = c.remote_text;
        self.pending = None;
        self.missing = false;
        self.save()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            key: self.key.clone(), location: self.location.clone(), title: self.title.clone(), format: self.format.clone(),
            syntax: Some(self.syntax.clone()), text: self.buffer.text(), base: self.base.clone(),
            base_text: Some(self.base_text.clone()), pending_save: self.pending.as_ref().map(|p| p.text.clone()),
        }
    }

    pub fn restore(s: Snapshot) -> Self {
        let base_text = s.base_text.unwrap_or_default();
        let mut b = Buffer::new(&s.text);
        let mut pending = None;
        if let Some(p) = s.pending_save {
            let rev = if p == s.text { b.revision() } else { u64::MAX };
            pending = Some(Pending { text: p, rev });
        }
        if s.base.is_none() || s.text != base_text { b.mark_unsaved(); }
        Self {
            key: s.key, title: s.title, location: s.location, buffer: b, format: s.format,
            syntax: s.syntax.unwrap_or("Plain Text".into()), base: s.base, base_text, pending, ..Self::untitled(1)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::buffer::Group;
    use crate::local::LocalMachine;
    use crate::sync;

    struct Fix { _d: tempfile::TempDir, p: String, m: LocalMachine, doc: Document }

    async fn open(text: &str) -> Fix {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.txt").to_str().unwrap().to_owned();
        std::fs::write(&p, text).unwrap();
        let m = LocalMachine::default();
        let l = sync::load(&m, &p, 1 << 20).await.unwrap();
        let doc = Document::from_loaded(Location::local(p.clone()), l, None).unwrap();
        Fix { _d: d, p, m, doc }
    }
    impl Fix {
        fn disk(&self) -> String { std::fs::read_to_string(&self.p).unwrap() }
        async fn run(&mut self, j: SaveJob) -> Outcome {
            let r = sync::save(&self.m, &j.location.path, j.expect.clone(), &j.data).await;
            self.doc.finish_save(j, r)
        }
        async fn now(&self) -> FsResult<Loaded> { sync::load(&self.m, &self.p, 1 << 20).await }
    }

    #[tokio::test]
    async fn offline_save_is_applied_after_reconnecting_without_later_edits() {
        let mut f = open("a\n").await;
        f.doc.buffer.insert("1", Group::Single);
        let j = f.doc.save().unwrap().unwrap();
        assert_eq!(f.doc.finish_save(j, Err(FsError::Disconnected)), Outcome::Deferred);
        f.doc.buffer.insert("2", Group::Single);
        // The application crashes and is restarted in between.
        f.doc = Document::restore(serde_json::from_str(&serde_json::to_string(&f.doc.snapshot()).unwrap()).unwrap());
        let now = f.now().await;
        let Reconcile::Save(j) = f.doc.reconcile(now) else { panic!() };
        assert_eq!(f.run(*j).await, Outcome::Saved);
        assert_eq!(f.disk(), "1a\n");
        assert_eq!(f.doc.buffer.text(), "12a\n");
        assert!(f.doc.buffer.modified());
    }

    #[tokio::test]
    async fn remote_change_refreshes_clean_document_only() {
        let mut f = open("a\nb\n").await;
        std::fs::write(&f.p, "a\nB\n").unwrap();
        let now = f.now().await;
        assert!(matches!(f.doc.reconcile(now), Reconcile::Refreshed));
        assert_eq!((f.doc.buffer.text().as_str(), f.doc.dirty()), ("a\nB\n", false));
        f.doc.buffer.insert("mine ", Group::Single);
        std::fs::write(&f.p, "a\ntheirs\n").unwrap();
        let now = f.now().await;
        assert!(matches!(f.doc.reconcile(now), Reconcile::Conflict));
        assert_eq!(f.doc.buffer.text(), "mine a\nB\n");
        assert_eq!(f.doc.base_text, "a\nB\n");
    }

    #[tokio::test]
    async fn merge_result_rechecks_the_remote() {
        let mut f = open("a\n").await;
        f.doc.buffer.insert("x", Group::Single);
        std::fs::write(&f.p, "b\n").unwrap();
        let j = f.doc.save().unwrap().unwrap();
        assert_eq!(f.run(j).await, Outcome::Conflict);
        assert_eq!(f.disk(), "b\n");
        // The remote changes again while the user is merging.
        std::fs::write(&f.p, "c\n").unwrap();
        let j = f.doc.resolve("merged\n").unwrap().unwrap();
        assert_eq!(f.run(j).await, Outcome::Conflict);
        assert_eq!((f.disk().as_str(), f.doc.base_text.as_str()), ("c\n", "b\n"));
        let j = f.doc.resolve("merged 2\n").unwrap().unwrap();
        assert_eq!(f.run(j).await, Outcome::Saved);
        assert_eq!((f.disk().as_str(), f.doc.dirty()), ("merged 2\n", false));
    }

    #[tokio::test]
    async fn deletion_keeps_the_text_and_allows_recreating() {
        let mut f = open("a\n").await;
        std::fs::remove_file(&f.p).unwrap();
        let now = f.now().await;
        assert!(matches!(f.doc.reconcile(now), Reconcile::Missing));
        assert!(f.doc.dirty());
        let j = f.doc.save().unwrap().unwrap();
        assert_eq!(f.run(j).await, Outcome::Saved);
        assert_eq!((f.disk().as_str(), f.doc.dirty()), ("a\n", false));
    }

    #[tokio::test]
    async fn save_confirmed_only_by_the_disk() {
        let mut f = open("a\n").await;
        f.doc.buffer.insert("1", Group::Single);
        let j = f.doc.save().unwrap().unwrap();
        // Written, but the acknowledgement was lost with the connection.
        std::fs::write(&f.p, &j.data).unwrap();
        f.doc.finish_save(j, Err(FsError::Disconnected));
        let now = f.now().await;
        assert!(matches!(f.doc.reconcile(now), Reconcile::Unchanged));
        assert!(!f.doc.dirty());
    }
}
