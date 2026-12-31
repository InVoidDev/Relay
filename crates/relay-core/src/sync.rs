//! Saving without ever clobbering someone else's changes.

use crate::machine::*;
use crate::recovery::Keep;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

pub type Hash = [u8; 32];

pub fn hash(data: &[u8]) -> Hash {
    Sha256::digest(data).into()
}

/// The version of a file that an open document is based on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Base {
    pub hash: Hash,
    pub stat: Stat,
}

#[derive(Clone, Debug)]
pub struct Loaded {
    pub data: Vec<u8>,
    pub base: Base,
}

#[derive(Debug)]
pub enum Saved {
    Ok(Base),
    /// The file changed since `base`. Nothing was written.
    Conflict(Loaded),
    /// The file, or its directory, no longer exists. Nothing was written.
    Deleted,
    /// Saving under a new name would replace an existing file.
    Exists,
}

pub async fn load(m: &dyn Machine, path: &str, limit: u64) -> FsResult<Loaded> {
    for _ in 0..3 {
        let before = m.stat(path).await?;
        if before.kind != Kind::File {
            return Err(FsError::Other("not a regular file".into()));
        }
        if before.size > limit {
            return Err(FsError::TooLarge(before.size));
        }
        let data = m.read(path, limit).await?;
        let stat = m.stat(path).await?;
        // Retry when a writer was active, rather than keep a torn read.
        // Special files such as /proc entries report a size of zero.
        if (stat.mtime, stat.size) == (before.mtime, before.size)
            && (stat.size == data.len() as u64 || stat.size == 0)
        {
            return Ok(Loaded { base: Base { hash: hash(&data), stat }, data });
        }
    }
    Err(FsError::Other("the file keeps changing while it is being read".into()))
}

/// The hash and size of a file, read piece by piece.
pub async fn digest(m: &dyn Machine, path: &str, limit: u64) -> FsResult<(Hash, u64)> {
    let mut r = m.open_read(path).await?;
    let (mut h, mut n, mut buf) = (Sha256::new(), 0u64, vec![0u8; 256 << 10]);
    loop {
        let k = tokio::time::timeout(std::time::Duration::from_secs(60), r.read(&mut buf)).await.map_err(|_| FsError::Other("the machine stopped sending the file".into()))??;
        if k == 0 { return Ok((h.finalize().into(), n)); }
        n += k as u64;
        if n > limit { return Err(FsError::TooLarge(n)); }
        h.update(&buf[..k]);
    }
}

/// How much larger than ours another version may be to be looked at. Without
/// a limit, a server could fill the memory of this computer.
const SLACK: u64 = 64 << 20;

/// What to require of the destination before writing.
#[derive(Clone, Debug)]
pub enum Expect {
    /// The file must still be this version, whose size was so.
    Version(Hash, u64),
    /// Nothing may exist at the path.
    Absent,
}

/// Writes `data` to `path` provided the destination is still what we expect.
///
/// The destination's *content* is compared, never only its timestamp: SFTP
/// timestamps have one-second resolution and can be forged by tools.
///
/// The file is replaced in one step wherever that is possible. Only where it
/// is known not to be, see `Step`, it is rewritten in place, and only after
/// `keep` has a verified copy of its bytes. Any other failure, such as a full
/// disk, leaves it as it is.
pub async fn save(m: &dyn Machine, path: &str, expect: Expect, data: &[u8], keep: Option<&Keep>) -> FsResult<Saved> {
    // Write through symlinks instead of replacing the link with a file.
    let target = match m.canonicalize(path).await {
        Ok(p) => p,
        Err(FsError::Disconnected) => return Err(FsError::Disconnected),
        // OpenSSH canonicalises missing files; other servers may refuse.
        Err(_) => path.to_owned(),
    };
    if let Some(k) = keep { k.rescue.sweep(m).await; }
    let current = match m.stat(&target).await {
        Ok(s) => Some(s),
        Err(FsError::NotFound) => None,
        Err(e) => return Err(e),
    };
    let (stat, expected) = match (current, &expect) {
        (None, Expect::Version(..)) => return Ok(Saved::Deleted),
        (Some(_), Expect::Absent) => return Ok(Saved::Exists),
        (None, Expect::Absent) => return create(m, &target, data, keep).await,
        (Some(s), Expect::Version(h, n)) => (s, Wanted { hash: *h, limit: SLACK.saturating_add(*n).saturating_add(data.len() as u64) }),
    };
    if stat.kind != Kind::File {
        return Err(FsError::Other("not a regular file".into()));
    }
    match look(m, &target, &expected, data, keep.is_some_and(|k| k.history.is_some())).await? {
        Err(other) => return Ok(other),
        Ok(Some(old)) => if let Some(k) = keep { k.previous(old).await?; },
        Ok(None) => {}
    }
    match replace(m, &target, &stat, &expected, data, keep).await? {
        Step::Done(s) => Ok(s),
        Step::NotPossible(why) => in_place(m, &target, &expected, data, keep, why).await,
    }
}

struct Wanted { hash: Hash, limit: u64 }

enum Step {
    Done(Saved),
    /// The file cannot be replaced in one step, for a reason that says nothing
    /// against writing to it.
    NotPossible(&'static str),
}

/// Writes a file that must not exist yet. It appears complete or not at all.
async fn create(m: &dyn Machine, target: &str, data: &[u8], keep: Option<&Keep>) -> FsResult<Saved> {
    let tmp = match put_sibling(m, target, data, None, keep).await {
        Ok(t) => t,
        Err(e) => return Err(e),
    };
    let r = m.rename(&tmp, target).await;
    if r.is_err() { clear(m, &tmp, keep).await; }
    match r {
        Ok(()) => finish(m, target, data).await,
        Err(FsError::Exists) => Ok(Saved::Exists),
        Err(e) => Err(e),
    }
}

/// Preferred path: a complete temporary sibling, atomically renamed over the
/// original, so an interrupted save can never leave a truncated file.
async fn replace(m: &dyn Machine, target: &str, stat: &Stat, expected: &Wanted, data: &[u8], keep: Option<&Keep>) -> FsResult<Step> {
    let tmp = match put_sibling(m, target, data, stat.mode, keep).await {
        Ok(t) => t,
        // For example a writable file in a directory we may not write to.
        Err(FsError::PermissionDenied) => return Ok(Step::NotPossible("its folder cannot be written to")),
        Err(e) => return Err(e),
    };
    let r = async {
        match m.keep_metadata(target, &tmp).await {
            Ok(true) => {}
            Err(FsError::Disconnected) => return Err(FsError::Disconnected),
            Ok(false) | Err(_) => return Ok(Step::NotPossible("it has other names or attributes that a new file would not have")),
        }
        let t = m.stat(&tmp).await?;
        if t.size != data.len() as u64 { return Err(FsError::Other("the new content did not arrive completely".into())); }
        if (t.uid, t.gid) != (stat.uid, stat.gid) || t.mode != stat.mode { return Ok(Step::NotPossible("a new file would belong to someone else")); }
        // Narrow the window between the check and the rename.
        if let Err(other) = look(m, target, expected, data, false).await? { return Ok(Step::Done(other)); }
        match m.replace(&tmp, target).await {
            Ok(true) => finish(m, target, data).await.map(Step::Done),
            Ok(false) => Ok(Step::NotPossible("the machine cannot replace files in one step")),
            Err(FsError::PermissionDenied) => Ok(Step::NotPossible("it may be changed but not replaced")),
            Err(e) => Err(e),
        }
    }.await;
    // Gone already if it has replaced the file.
    if !matches!(r, Ok(Step::Done(Saved::Ok(_)))) { clear(m, &tmp, keep).await; }
    r
}

/// Rewrites the file itself, which an interruption can leave incomplete. So
/// its content is kept here until the new one has been read back.
async fn in_place(m: &dyn Machine, target: &str, expected: &Wanted, data: &[u8], keep: Option<&Keep>, why: &str) -> FsResult<Saved> {
    let refuse = |e: String| FsError::Other(format!("it cannot be replaced in one step, as {why}, and {e}. It was not changed"));
    let Some(keep) = keep else { return Err(refuse("no copy of it can be kept".into())) };
    let old = match look(m, target, expected, data, true).await? {
        Err(other) => return Ok(other),
        Ok(b) => std::sync::Arc::new(b.unwrap_or_default()),
    };
    let copy = keep.rescue.keep(&keep.location, old.clone()).await.map_err(|e| refuse(format!("its content could not be copied to this computer first ({e})")))?;
    let ours = hash(data);
    let limit = expected.limit;
    let error = match m.write_in_place(target, data).await {
        Ok(()) => match digest(m, target, limit).await {
            Ok((h, _)) if h == ours => { copy.done(); return finish(m, target, data).await; }
            Ok(_) => FsError::Other("the file does not contain what was written".into()),
            Err(e) => e,
        },
        Err(e) => e,
    };
    if error == FsError::Disconnected {
        copy.leave(&format!("The connection was lost while {} was being written, so it may be incomplete there.", keep.location.path));
        return Err(error);
    }
    // Often it could not even be opened.
    let intact = async || digest(m, target, limit).await.is_ok_and(|d| d.0 == expected.hash);
    if intact().await { copy.done(); return Err(error); }
    if m.write_in_place(target, &old).await.is_ok() && intact().await {
        copy.done();
        return Err(FsError::Other(format!("{error}. The previous content was put back")));
    }
    copy.leave(&format!("Writing {} failed, and it may be incomplete now.", keep.location.path));
    Err(error)
}

/// `Ok` when the file is still the expected version, with its bytes if wanted.
async fn look(m: &dyn Machine, path: &str, expected: &Wanted, ours: &[u8], bytes: bool) -> FsResult<Result<Option<Vec<u8>>, Saved>> {
    if !bytes {
        match digest(m, path, expected.limit).await {
            Ok((h, _)) if h == expected.hash => return Ok(Ok(None)),
            Ok(_) => {}
            Err(FsError::NotFound) => return Ok(Err(Saved::Deleted)),
            Err(e) => return Err(e),
        }
    }
    match load(m, path, expected.limit).await {
        Ok(l) if l.base.hash == expected.hash => Ok(Ok(Some(l.data))),
        // Someone, possibly an earlier attempt of ours whose confirmation was
        // lost with the connection, already wrote exactly this content.
        Ok(l) if l.data == ours => Ok(Err(Saved::Ok(l.base))),
        Ok(l) => Ok(Err(Saved::Conflict(l))),
        Err(FsError::NotFound) => Ok(Err(Saved::Deleted)),
        Err(e) => Err(e),
    }
}

async fn finish(m: &dyn Machine, path: &str, data: &[u8]) -> FsResult<Saved> {
    let stat = m.stat(path).await?;
    if stat.size != data.len() as u64 {
        // Either the write was cut short or someone wrote right after us.
        let l = load(m, path, SLACK.saturating_add(data.len() as u64)).await?;
        return Ok(if l.data == data { Saved::Ok(l.base) } else { Saved::Conflict(l) });
    }
    Ok(Saved::Ok(Base { hash: hash(data), stat }))
}

/// Writes a new file beside `target` and returns its path.
async fn put_sibling(m: &dyn Machine, target: &str, data: &[u8], mode: Option<u32>, keep: Option<&Keep>) -> FsResult<String> {
    for _ in 0..4 {
        let tmp = temp_sibling(target);
        match m.create_new(&tmp, data, mode).await {
            Ok(()) => return Ok(tmp),
            // Not ours, so it stays.
            Err(FsError::Exists) => {}
            Err(e) => { clear(m, &tmp, keep).await; return Err(e); }
        }
    }
    Err(FsError::Other("no temporary file could be created beside it".into()))
}

/// Removes a temporary file of ours, later if that is impossible now.
async fn clear(m: &dyn Machine, tmp: &str, keep: Option<&Keep>) {
    match m.remove_file(tmp).await {
        Ok(()) | Err(FsError::NotFound) => {}
        Err(_) => if let Some(k) = keep { k.rescue.litter(m.id(), tmp); },
    }
}

fn temp_sibling(path: &str) -> String {
    let dir = crate::path::parent(path).unwrap_or("");
    let name: String = crate::path::name(path).chars().take(60).collect();
    crate::path::join(dir, &format!(".{name}.relay-{:08x}", rand::random::<u32>()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::{Fault, Faulty};
    use crate::local::LocalMachine;
    use crate::recovery::{History, Rescue};
    use std::sync::{Arc, Mutex};

    struct Fx { d: tempfile::TempDir, p: String, keep: Keep }
    fn fx(content: &str) -> Fx {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("work")).unwrap();
        let f = d.path().join("work/f.txt");
        std::fs::write(&f, content).unwrap();
        let p = crate::path::from_native(&std::fs::canonicalize(&f).unwrap());
        let state = d.path().join("state");
        let keep = Keep { location: Location::local(p.clone()), history: Some(Arc::new(History::new(&state, 5, 5).unwrap())), strict: false, rescue: Rescue::new(&state).unwrap() };
        Fx { d, p, keep }
    }
    impl Fx {
        async fn save(&self, m: &dyn Machine, base: &str, new: &str) -> FsResult<Saved> { save(m, &self.p, Expect::Version(hash(base.as_bytes()), base.len() as u64), new.as_bytes(), Some(&self.keep)).await }
        fn disk(&self) -> String { std::fs::read_to_string(&self.p).unwrap() }
        fn files(&self) -> usize { std::fs::read_dir(self.d.path().join("work")).unwrap().count() }
        fn rescued(&self) -> Vec<String> {
            let all = |p: std::path::PathBuf| std::fs::read_dir(p).unwrap().flatten().map(|e| e.path()).collect::<Vec<_>>();
            all(self.d.path().join("state/rescue")).into_iter().flat_map(all).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("content-")).map(|p| std::fs::read_to_string(p).unwrap()).collect()
        }
        fn history(&self) -> Vec<String> { self.keep.history.as_ref().unwrap().versions(&self.keep.location).iter().map(|v| std::fs::read_to_string(&v.path).unwrap()).collect() }
    }
    const FULL: fn() -> FsError = || FsError::Other("no space left on device".into());

    #[tokio::test]
    async fn detects_same_size_same_mtime_change() {
        let f = fx("one");
        let t = std::fs::metadata(&f.p).unwrap().modified().unwrap();
        std::fs::write(&f.p, "two").unwrap();
        std::fs::File::options().write(true).open(&f.p).unwrap().set_modified(t).unwrap();
        assert!(matches!(f.save(&LocalMachine::default(), "one", "mine").await, Ok(Saved::Conflict(l)) if l.data == b"two"));
        assert_eq!((f.disk().as_str(), f.files()), ("two", 1));
    }

    #[tokio::test]
    async fn missing_and_existing_targets() {
        let f = fx("x");
        let m = LocalMachine::default();
        std::fs::remove_file(&f.p).unwrap();
        assert!(matches!(f.save(&m, "", "x").await, Ok(Saved::Deleted)));
        assert!(matches!(save(&m, &f.p, Expect::Absent, b"x", None).await, Ok(Saved::Ok(_))));
        assert!(matches!(save(&m, &f.p, Expect::Absent, b"y", None).await, Ok(Saved::Exists)));
        assert_eq!((f.disk().as_str(), f.files()), ("x", 1));
        // One that appears while the new file is being written stays too.
        std::fs::remove_file(&f.p).unwrap();
        let p = f.p.clone();
        let m = Faulty::new(move |op, _| { if op == "rename" { std::fs::write(&p, "theirs").unwrap(); } None });
        assert!(matches!(save(&m, &f.p, Expect::Absent, b"y", None).await, Ok(Saved::Exists)));
        assert_eq!((f.disk().as_str(), f.files()), ("theirs", 1));
        // A full disk leaves no half of a new file.
        std::fs::remove_file(&f.p).unwrap();
        let m = Faulty::new(|op, _| (op == "create").then(|| Fault::Cut(1, FULL())));
        assert!(save(&m, &f.p, Expect::Absent, b"y", None).await.is_err());
        assert_eq!(f.files(), 0);
    }

    #[tokio::test]
    async fn failures_leave_the_file_as_it_is() {
        // Wherever a disk fills up or a server gives up, nothing is written over the file.
        for (op, fault) in [("create", Fault::Cut(2, FULL())), ("create", Fault::Fail(FULL())), ("create", Fault::Cut(2, FsError::Disconnected)), ("replace", Fault::Fail(FULL())), ("replace", Fault::Fail(FsError::Disconnected)), ("stat", Fault::Fail(FULL())), ("open", Fault::Fail(FULL()))] {
            let f = fx("precious");
            let (seen, fault) = (Arc::new(Mutex::new(vec![])), Mutex::new(Some(fault)));
            let s = seen.clone();
            let m = Faulty::new(move |o, _| { s.lock().unwrap().push(o.to_owned()); if o == op { fault.lock().unwrap().take() } else { None } });
            assert!(f.save(&m, "precious", "new text").await.is_err(), "{op}");
            assert_eq!((f.disk().as_str(), f.files(), f.rescued().len()), ("precious", 1, 0), "{op}");
            assert!(!seen.lock().unwrap().iter().any(|o| o == "write"), "{op}: never in place");
            assert!(matches!(f.save(&LocalMachine::default(), "precious", "new text").await, Ok(Saved::Ok(_))));
        }
    }

    #[tokio::test]
    async fn files_that_cannot_be_replaced_are_rewritten_with_a_copy() {
        for reason in ["metadata", "replace"] {
            let f = fx("precious");
            // It works, and nothing stays behind.
            let m = Faulty::new(move |o, _| (o == reason).then_some(Fault::Cannot));
            assert!(matches!(f.save(&m, "precious", "new").await, Ok(Saved::Ok(_))));
            assert_eq!((f.disk().as_str(), f.files(), f.rescued().len()), ("new", 1, 0));
            assert_eq!(f.history(), ["precious"], "the bytes that were there");

            // Writing fails half way, and the old content comes back.
            let first = Mutex::new(true);
            let m = Faulty::new(move |o, _| if o == reason { Some(Fault::Cannot) } else { (o == "write" && std::mem::take(&mut *first.lock().unwrap())).then(|| Fault::Cut(1, FULL())) });
            let e = f.save(&m, "new", "newer").await.unwrap_err().to_string();
            assert!(e.contains("put back"), "{e}");
            assert_eq!((f.disk().as_str(), f.files(), f.rescued().len()), ("new", 1, 0));

            // It cannot even be put back: the copy stays, and the user is told where.
            let m = Faulty::new(move |o, _| if o == reason { Some(Fault::Cannot) } else { (o == "write").then(|| Fault::Cut(1, FULL())) });
            f.save(&m, "new", "newer").await.unwrap_err();
            assert_eq!((f.disk().as_str(), f.rescued()), ("n", vec!["new".to_owned()]));
            assert!(f.keep.rescue.notices().iter().any(|n| n.contains("content-f.txt")));

            // Without a copy nothing is touched.
            std::fs::write(&f.p, "new").unwrap();
            let state = f.d.path().join("state/rescue");
            std::fs::remove_dir_all(&state).unwrap();
            std::fs::write(&state, "in the way").unwrap();
            let m = Faulty::new(move |o, _| { assert_ne!(o, "write"); (o == reason).then_some(Fault::Cannot) });
            assert!(f.save(&m, "new", "newer").await.unwrap_err().to_string().contains("not changed"));
            assert!(save(&m, &f.p, Expect::Version(hash(b"new"), 3), b"newer", None).await.is_err());
            assert_eq!(f.disk(), "new");
        }
    }

    #[tokio::test]
    async fn a_connection_lost_while_rewriting_leaves_a_copy() {
        let f = fx("precious");
        let m = Faulty::new(|o, _| match o { "replace" => Some(Fault::Cannot), "write" => Some(Fault::Cut(3, FsError::Disconnected)), _ => None });
        assert_eq!(f.save(&m, "precious", "new text").await.unwrap_err(), FsError::Disconnected);
        assert_eq!((f.disk().as_str(), f.rescued()), ("new", vec!["precious".to_owned()]));
        assert_eq!(f.keep.rescue.notices().len(), 1);
    }

    #[tokio::test]
    async fn changes_during_a_save_are_noticed() {
        // After the first look, and right before the file is rewritten in place.
        for at in ["create", "metadata", "replace"] {
            let f = fx("base");
            let p = f.p.clone();
            let m = Faulty::new(move |o, _| { if o == at { std::fs::write(&p, "theirs").unwrap(); } (o == "replace").then_some(Fault::Cannot) });
            assert!(matches!(f.save(&m, "base", "mine").await, Ok(Saved::Conflict(l)) if l.data == b"theirs"), "{at}");
            assert_eq!((f.disk().as_str(), f.files(), f.rescued().len()), ("theirs", 1, 0));
        }
    }

    #[tokio::test]
    async fn history_has_the_bytes_and_can_be_required() {
        let mut f = fx("old");
        std::fs::remove_dir_all(f.d.path().join("state/history")).unwrap();
        std::fs::write(f.d.path().join("state/history"), "in the way").unwrap();
        // Saving goes on, but says so.
        assert!(matches!(f.save(&LocalMachine::default(), "old", "new").await, Ok(Saved::Ok(_))));
        assert_eq!(f.keep.rescue.notices().len(), 1);
        f.keep.strict = true;
        assert!(f.save(&LocalMachine::default(), "new", "newer").await.is_err());
        assert_eq!(f.disk(), "new");
    }

    #[tokio::test]
    async fn temporary_files_go_after_reconnecting() {
        let f = fx("old");
        let down = Arc::new(Mutex::new(false));
        let d = down.clone();
        let m = Faulty::new(move |o, _| { let mut d = d.lock().unwrap(); *d |= o == "replace"; d.then_some(Fault::Fail(FsError::Disconnected)) });
        assert!(f.save(&m, "old", "new").await.is_err());
        assert_eq!((f.disk().as_str(), f.files()), ("old", 2));
        let m = Faulty::new(|_, _| None);
        assert!(matches!(f.save(&m, "old", "new").await, Ok(Saved::Ok(_))));
        assert_eq!((f.disk().as_str(), f.files()), ("new", 1));
    }

    #[tokio::test]
    async fn much_larger_versions_are_not_loaded() {
        let f = fx("old");
        std::fs::File::options().write(true).open(&f.p).unwrap().set_len(200 << 20).unwrap();
        assert!(matches!(f.save(&LocalMachine::default(), "old", "new").await, Err(FsError::TooLarge(_))));
        assert_eq!(std::fs::metadata(&f.p).unwrap().len(), 200 << 20);
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        #[tokio::test]
        async fn keeps_mode_names_and_attributes() {
            let f = fx("one");
            std::fs::set_permissions(&f.p, std::fs::Permissions::from_mode(0o751)).unwrap();
            #[cfg(target_os = "linux")]
            let has = {
                let c = |s: &str| std::ffi::CString::new(s).unwrap();
                // SAFETY: the strings end with a zero and the length is right.
                unsafe { libc::setxattr(c(&f.p).as_ptr(), c("user.note").as_ptr(), b"kept".as_ptr().cast(), 4, 0) == 0 }
            };
            let m = LocalMachine::default();
            let before = std::fs::metadata(&f.p).unwrap().ino();
            assert!(matches!(f.save(&m, "one", "two").await, Ok(Saved::Ok(_))));
            let now = std::fs::metadata(&f.p).unwrap();
            assert_eq!((f.disk().as_str(), now.mode() & 0o777, f.files()), ("two", 0o751, 1));
            assert_ne!(now.ino(), before, "replaced in one step");
            #[cfg(target_os = "linux")]
            if has {
                let c = |s: &str| std::ffi::CString::new(s).unwrap();
                let mut b = [0u8; 8];
                // SAFETY: as above.
                assert_eq!(unsafe { libc::getxattr(c(&f.p).as_ptr(), c("user.note").as_ptr(), b.as_mut_ptr().cast(), 8) }, 4);
            }
            // A second name goes on to show the same content.
            let other = f.d.path().join("work/other");
            std::fs::hard_link(&f.p, &other).unwrap();
            assert!(matches!(f.save(&m, "two", "three").await, Ok(Saved::Ok(_))));
            assert_eq!((std::fs::read_to_string(&other).unwrap().as_str(), f.rescued().len()), ("three", 0));
        }

        #[tokio::test]
        async fn writes_through_symlinks_and_unwritable_dirs() {
            // Permissions do not hold back the system administrator.
            // SAFETY: a plain system call.
            if unsafe { libc::geteuid() } == 0 { return; }
            let f = fx("one");
            let link = f.d.path().join("link");
            std::os::unix::fs::symlink(&f.p, &link).unwrap();
            let dir = f.d.path().join("work");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let r = save(&LocalMachine::default(), link.to_str().unwrap(), Expect::Version(hash(b"one"), 3), b"two", Some(&f.keep)).await;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(matches!(r, Ok(Saved::Ok(_))));
            assert!(link.symlink_metadata().unwrap().is_symlink());
            assert_eq!(f.disk(), "two");
        }
    }
}
