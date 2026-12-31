//! An open document and its relationship with the file it came from.
//!
//! The state machine here decides what happens after saves, disconnections
//! and external changes. It performs no I/O itself.

use crate::buffer::Buffer;
use crate::machine::{FsError, FsResult, Location};
use crate::recovery::Snapshot;
use crate::sync::{Base, Expect, Loaded, Saved, hash};
use crate::text::{self, Format, TextError};
use ropey::Rope;

/// Content the user asked to save that has not reached the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub text: Rope,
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
    /// Shares its memory with `buffer` where they are equal.
    pub base_text: Rope,
    pub pending: Option<Pending>,
    pub conflict: Option<Conflict>,
    /// The file disappeared from its machine.
    pub missing: bool,
    pub saving: bool,
}

/// A save in flight. Cheap to make and to copy: the bytes are only produced
/// where they are written.
#[derive(Clone, Debug)]
pub struct SaveJob {
    pub location: Location,
    pub expect: Expect,
    pub format: Format,
    pub text: Rope,
    pub rev: u64,
}

impl SaveJob {
    pub fn data(&self) -> Result<Vec<u8>, TextError> { text::encode_rope(&self.text, &self.format) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Saved,
    /// Kept locally until the machine is reachable again.
    Deferred,
    Conflict,
    Missing,
    /// Something else is where the document was to be saved under a new name,
    /// or what was to be replaced there has changed. The document itself is as
    /// it was.
    Exists,
    /// What was to be replaced under a new name is not there any more.
    Vacant,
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
            buffer: Buffer::new(""), format: Format::default(), syntax: "Plain Text".into(), base: None, base_text: Rope::new(),
            pending: None, conflict: None, missing: false, saving: false,
        }
    }

    pub fn from_loaded(location: Location, l: Loaded, encoding: Option<&str>) -> Result<Self, TextError> {
        let (t, format) = text::decode_owned(l.data, encoding)?;
        let syntax = crate::highlight::detect(location.name(), t.lines().next().unwrap_or("")).name.clone();
        let buffer = Buffer::new(&t);
        Ok(Self {
            title: location.name().to_owned(), base_text: buffer.rope().clone(), buffer, format, syntax,
            base: Some(l.base), location: Some(location), ..Self::untitled(1)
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

    fn job(&self, location: Location, expect: Expect, text: Rope, rev: u64) -> SaveJob {
        SaveJob { format: self.format.clone(), location, expect, text, rev }
    }

    fn expect(&self) -> Expect {
        match &self.base {
            Some(b) if !self.missing => Expect::Version(b.hash, b.stat.size),
            _ => Expect::Absent,
        }
    }

    /// Prepares saving the current text to its own location.
    pub fn save(&mut self) -> Option<SaveJob> {
        let l = self.location.clone()?;
        self.saving = true;
        Some(self.job(l, self.expect(), self.buffer.rope().clone(), self.buffer.revision()))
    }

    /// `replace` is the version the user agreed to overwrite, if any.
    pub fn save_as(&mut self, location: Location, replace: Option<Base>) -> SaveJob {
        let expect = replace.map_or(Expect::Absent, |b| Expect::Version(b.hash, b.stat.size));
        self.saving = true;
        self.job(location, expect, self.buffer.rope().clone(), self.buffer.revision())
    }

    pub fn finish_save(&mut self, job: SaveJob, result: FsResult<Saved>) -> Outcome {
        self.saving = false;
        let own = self.location.as_ref() == Some(&job.location);
        match result {
            Ok(Saved::Ok(base)) => {
                if !own {
                    self.title = job.location.name().to_owned();
                    let first = job.text.get_line(0).map(|l| l.to_string()).unwrap_or_default();
                    self.syntax = crate::highlight::detect(job.location.name(), first.trim_end()).name.clone();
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
            // Under another name, nothing that happens says anything about
            // the document's own file.
            Ok(Saved::Conflict(_) | Saved::Exists) if !own => Outcome::Exists,
            Ok(Saved::Deleted) if !own => Outcome::Vacant,
            Ok(Saved::Conflict(l)) => {
                self.pending = Some(Pending { text: job.text, rev: job.rev });
                self.set_conflict(l)
            }
            Ok(Saved::Deleted) => {
                self.missing = true;
                Outcome::Missing
            }
            Ok(Saved::Exists) => Outcome::Exists,
            Err(FsError::Disconnected) if own => {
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
                // A new file whose first save is still waiting.
                if self.base.is_none() && !self.missing && let (Some(p), Some(l)) = (self.pending.clone(), self.location.clone()) {
                    self.saving = true;
                    return Reconcile::Save(Box::new(self.job(l, Expect::Absent, p.text, p.rev)));
                }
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
            if let (Some(p), Some(loc)) = (self.pending.clone(), self.location.clone()) {
                self.saving = true;
                return Reconcile::Save(Box::new(self.job(loc, self.expect(), p.text, p.rev)));
            }
            return Reconcile::Unchanged;
        }
        // The pending text may have arrived just before the connection broke.
        if let Some(p) = &self.pending
            && text::encode_rope(&p.text, &self.format).is_ok_and(|d| hash(&d) == l.base.hash) {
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
                self.base_text = self.buffer.rope().clone();
                Reconcile::Refreshed
            }
            Err(_) => Reconcile::Unchanged,
        }
    }

    /// Adopts a confirmed merge result and prepares saving it over exactly
    /// the remote version that was merged.
    pub fn resolve(&mut self, result: &str) -> Option<SaveJob> {
        let c = self.conflict.take()?;
        self.buffer.set_text(result);
        self.buffer.mark_unsaved();
        self.base = Some(c.remote);
        self.base_text = Rope::from(c.remote_text);
        self.pending = None;
        self.missing = false;
        self.save()
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            key: self.key.clone(), location: self.location.clone(), title: self.title.clone(), format: self.format.clone(),
            syntax: Some(self.syntax.clone()), text: self.buffer.rope().clone(), base: self.base.clone(),
            base_text: Some(self.base_text.clone()), pending_save: self.pending.as_ref().map(|p| p.text.clone()),
        }
    }

    pub fn restore(s: Snapshot) -> Self {
        let base_text = s.base_text.unwrap_or_default();
        let mut b = Buffer::new(&s.text.to_string());
        let mut pending = None;
        if let Some(p) = s.pending_save {
            let rev = if p == s.text { b.revision() } else { u64::MAX };
            pending = Some(Pending { text: p, rev });
        }
        // Equal texts are one again.
        let base_text = if s.text == base_text { b.rope().clone() } else { base_text };
        if s.base.is_none() || s.text != base_text { b.mark_unsaved(); }
        Self {
            key: s.key, title: s.title, location: s.location, buffer: b, format: s.format,
            syntax: s.syntax.unwrap_or("Plain Text".into()), base: s.base, base_text, pending, ..Self::untitled(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::Group;
    use crate::local::LocalMachine;
    use crate::sync;

    struct Fix { _d: tempfile::TempDir, p: String, m: LocalMachine, doc: Document }

    async fn open(text: &str) -> Fix {
        let d = tempfile::tempdir().unwrap();
        let p = crate::path::from_native(&d.path().join("f.txt"));
        std::fs::write(&p, text).unwrap();
        let m = LocalMachine::default();
        let l = sync::load(&m, &p, 1 << 20).await.unwrap();
        let doc = Document::from_loaded(Location::local(p.clone()), l, None).unwrap();
        Fix { _d: d, p, m, doc }
    }
    impl Fix {
        fn disk(&self) -> String { std::fs::read_to_string(&self.p).unwrap() }
        async fn run(&mut self, j: SaveJob) -> Outcome {
            let r = sync::save(&self.m, &j.location.path, j.expect.clone(), &j.data().unwrap(), None).await;
            self.doc.finish_save(j, r)
        }
        async fn now(&self) -> FsResult<Loaded> { sync::load(&self.m, &self.p, 1 << 20).await }
    }

    #[tokio::test]
    async fn offline_save_is_applied_after_reconnecting_without_later_edits() {
        let mut f = open("a\n").await;
        f.doc.buffer.insert("1", Group::Single);
        let j = f.doc.save().unwrap();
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
        let j = f.doc.save().unwrap();
        assert_eq!(f.run(j).await, Outcome::Conflict);
        assert_eq!(f.disk(), "b\n");
        // The remote changes again while the user is merging.
        std::fs::write(&f.p, "c\n").unwrap();
        let j = f.doc.resolve("merged\n").unwrap();
        assert_eq!(f.run(j).await, Outcome::Conflict);
        assert_eq!((f.disk().as_str(), f.doc.base_text.to_string().as_str()), ("c\n", "b\n"));
        let j = f.doc.resolve("merged 2\n").unwrap();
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
        let j = f.doc.save().unwrap();
        assert_eq!(f.run(j).await, Outcome::Saved);
        assert_eq!((f.disk().as_str(), f.doc.dirty()), ("a\n", false));
    }

    #[tokio::test]
    async fn save_confirmed_only_by_the_disk() {
        let mut f = open("a\n").await;
        f.doc.buffer.insert("1", Group::Single);
        let j = f.doc.save().unwrap();
        // Written, but the acknowledgement was lost with the connection.
        std::fs::write(&f.p, j.data().unwrap()).unwrap();
        f.doc.finish_save(j, Err(FsError::Disconnected));
        let now = f.now().await;
        assert!(matches!(f.doc.reconcile(now), Reconcile::Unchanged));
        assert!(!f.doc.dirty());
    }

    #[tokio::test]
    async fn saving_elsewhere_never_changes_the_original_state() {
        let mut f = open("a\n").await;
        let own = f.doc.location.clone();
        f.doc.buffer.insert("mine ", Group::Single);
        let other = Location::local(crate::path::join(crate::path::parent(&f.p).unwrap(), "other.txt"));
        std::fs::write(&other.path, "theirs").unwrap();
        let state = |d: &Document| (d.location.clone(), d.base.clone(), d.base_text.to_string(), d.buffer.text(), d.pending.clone(), d.conflict.clone(), d.missing, d.saving);
        let before = state(&f.doc);
        // Something is there; the user agrees to replace it, but it changes again, and then it is gone.
        let j = f.doc.save_as(other.clone(), None);
        assert_eq!(f.run(j).await, Outcome::Exists);
        assert_eq!(state(&f.doc), before);
        let agreed = sync::load(&f.m, &other.path, 100).await.unwrap().base;
        std::fs::write(&other.path, "theirs, newer").unwrap();
        let j = f.doc.save_as(other.clone(), Some(agreed.clone()));
        assert_eq!(f.run(j).await, Outcome::Exists);
        assert_eq!(state(&f.doc), before);
        assert_eq!(std::fs::read_to_string(&other.path).unwrap(), "theirs, newer");
        std::fs::remove_file(&other.path).unwrap();
        let j = f.doc.save_as(other.clone(), Some(agreed));
        assert_eq!(f.run(j).await, Outcome::Vacant);
        assert_eq!(state(&f.doc), before);
        let j = f.doc.save_as(other.clone(), None);
        assert_eq!(f.doc.finish_save(j, Err(FsError::Disconnected)), Outcome::Failed("not connected".into()));
        assert_eq!(state(&f.doc), before);
        assert_eq!((f.disk().as_str(), &own), ("a\n", &before.0));
        // At last it works, and the document lives there.
        let j = f.doc.save_as(other.clone(), None);
        assert_eq!(f.run(j).await, Outcome::Saved);
        assert_eq!((f.doc.location.as_ref(), f.doc.dirty(), f.disk().as_str()), (Some(&other), false, "a\n"));
        // The same for a document that was never saved.
        let mut d = Document::untitled(1);
        d.buffer.insert("x", Group::Single);
        let j = d.save_as(other.clone(), Some(Base { hash: hash(b"?"), stat: f.doc.base.clone().unwrap().stat }));
        let r = sync::save(&f.m, &j.location.path, j.expect.clone(), b"x", None).await;
        assert_eq!(d.finish_save(j, r), Outcome::Exists);
        assert!(d.conflict.is_none() && d.pending.is_none() && d.location.is_none());
    }

    #[tokio::test]
    async fn a_new_file_saved_offline_is_created_after_reconnecting() {
        let mut f = open("").await;
        std::fs::remove_file(&f.p).unwrap();
        f.doc = Document::for_new_file(Location::local(f.p.clone()));
        f.doc.buffer.insert("new\n", Group::Single);
        let j = f.doc.save().unwrap();
        assert_eq!(f.doc.finish_save(j, Err(FsError::Disconnected)), Outcome::Deferred);
        let now = f.now().await;
        let Reconcile::Save(j) = f.doc.reconcile(now) else { panic!("it was promised") };
        assert_eq!(f.run(*j).await, Outcome::Saved);
        assert_eq!((f.disk().as_str(), f.doc.dirty()), ("new\n", false));
    }

    #[test]
    fn copies_of_the_text_share_their_memory() {
        let text = "some line of text\n".repeat(100_000);
        let base = Base { hash: hash(text.as_bytes()), stat: crate::machine::Stat { kind: crate::machine::Kind::File, size: 0, mtime: 0, mode: None, uid: None, gid: None } };
        let mut d = Document::from_loaded(Location::local("/x"), Loaded { data: text.into_bytes(), base }, None).unwrap();
        let j = d.save().unwrap();
        assert!(d.base_text.is_instance(d.buffer.rope()) && j.text.is_instance(d.buffer.rope()) && d.snapshot().text.is_instance(d.buffer.rope()));
        let d = Document::restore(d.snapshot());
        assert!(d.base_text.is_instance(d.buffer.rope()));
    }
}
