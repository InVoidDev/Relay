//! Copying files and folders within and between machines.

use crate::machine::*;
use crate::sync::Hash;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default, Debug)]
pub struct Progress {
    pub total: AtomicU64,
    pub done: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn fraction(&self) -> f32 {
        let t = self.total.load(Ordering::Relaxed);
        if t == 0 { 0.0 } else { self.done.load(Ordering::Relaxed) as f32 / t as f32 }
    }
}

/// Something to copy, as it was when it was looked at.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Item { Dir(String), File { rel: String, size: u64, mode: Option<u32>, mtime: u64, link: bool } }

/// What was copied, with the content of each file.
#[derive(Debug)]
struct Copied { items: Vec<Item>, hashes: HashMap<String, Hash> }

fn at(base: &str, rel: &str) -> String { if rel.is_empty() { base.to_owned() } else { crate::path::join(base, rel) } }

/// What to do about links that lead out of what is copied. Their targets may
/// be private, which the name of a link does not tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// Copy nothing and fail with `FsError::Links`.
    Refuse,
    /// Copy everything else.
    Leave,
    /// Copy the files they lead to.
    Follow,
}

/// Everything below `from`, folders before their contents.
async fn walk(src: &dyn Machine, from: &str, links: Links, p: &Progress) -> FsResult<Vec<Item>> {
    let file = |rel: String, s: Stat, link: bool| Item::File { rel, size: s.size, mode: s.mode, mtime: s.mtime, link };
    let mut outside = Vec::new();
    // Where it really is. Not every server can tell, which counts as outside.
    let real = src.canonicalize(from).await.ok();
    if links == Links::Refuse {
        let parent = match crate::path::parent(from) { Some(d) => src.canonicalize(d).await.ok(), None => None };
        let direct = parent.map(|d| crate::path::join(&d, crate::path::name(from)));
        // Case does not count everywhere.
        if real.as_ref().map(|r| r.to_lowercase()) != direct.map(|d| d.to_lowercase()) && crate::path::parent(from).is_some() { return Err(FsError::Links(vec![crate::path::name(from).into()])); }
    }
    let top = src.stat(from).await?;
    if top.kind != Kind::Dir { return Ok(vec![file(String::new(), top, false)]); }
    let (mut items, mut stack) = (Vec::new(), vec![String::new()]);
    while let Some(rel) = stack.pop() {
        check(p)?;
        let mut files = Vec::new();
        for e in src.list(&at(from, &rel)).await? {
            // Machines check this too, but here a mistake would write elsewhere.
            if !crate::path::is_component(&e.name) { return Err(FsError::Other("it contains a file name that is a path".into())); }
            let r = if rel.is_empty() { e.name.clone() } else { crate::path::join(&rel, &e.name) };
            if e.symlink && (e.kind != Kind::File || links != Links::Follow) {
                let to = if e.kind == Kind::File { src.canonicalize(&at(from, &r)).await.ok() } else { None };
                let inside = to.zip(real.as_ref()).is_some_and(|(to, real)| crate::path::is_within(&to, real));
                if !inside { outside.push(r); continue; }
            }
            match e.kind {
                Kind::Dir => stack.push(r),
                Kind::File => files.push((r, e.symlink)),
                Kind::Other => return Err(FsError::Other(format!("{r} is not a regular file"))),
            }
        }
        items.push(Item::Dir(rel));
        for part in files.chunks(32) {
            check(p)?;
            let stats = futures::future::join_all(part.iter().map(|(r, _)| async move { src.stat(&at(from, r)).await })).await;
            for ((r, link), s) in part.iter().zip(stats) { items.push(file(r.clone(), s?, *link)); }
        }
        if items.len() > 2_000_000 { return Err(FsError::Other("there are too many files".into())); }
    }
    // Folders behind links could loop or lead anywhere, so they are never followed.
    if links != Links::Leave && !outside.is_empty() { return Err(FsError::Links(outside)); }
    Ok(items)
}

/// Whether `to` would be inside the folder `from`, also by way of links.
async fn inside(m: &dyn Machine, from: &str, to: &str) -> FsResult<bool> {
    if crate::path::is_within(to, from) { return Ok(true); }
    let (Some(a), Some(b)) = (crate::path::parent(from), crate::path::parent(to)) else { return Ok(true) };
    let (a, b) = (m.canonicalize(a).await?, m.canonicalize(b).await?);
    Ok(crate::path::is_within(&b, &crate::path::join(&a, crate::path::name(from))))
}

/// A name that does not exist yet in `dir`: `a.txt`, `a copy.txt`, `a copy 2.txt`.
pub async fn free_name(m: &dyn Machine, dir: &str, name: &str) -> FsResult<String> {
    let taken: Vec<String> = m.list(dir).await?.into_iter().map(|e| e.name).collect();
    let (stem, ext) = match name.rfind('.') { Some(i) if i > 0 => name.split_at(i), _ => (name, "") };
    Ok((0..).map(|i| match i { 0 => name.to_owned(), 1 => format!("{stem} copy{ext}"), i => format!("{stem} copy {i}{ext}") })
        .find(|n| !taken.contains(n)).unwrap())
}

/// Copies `from` to the new path `to`. Data written so far is removed when
/// the copy fails or is cancelled; the source is never touched.
pub async fn copy(src: Arc<dyn Machine>, from: &str, dst: Arc<dyn Machine>, to: &str, links: Links, p: &Progress) -> FsResult<()> {
    copy_items(&*src, from, &*dst, to, links, p).await.map(|_| ())
}

async fn copy_items(src: &dyn Machine, from: &str, dst: &dyn Machine, to: &str, links: Links, p: &Progress) -> FsResult<Copied> {
    if src.id() == dst.id() && inside(src, from, to).await? {
        return Err(FsError::Other("a folder cannot be put into itself".into()));
    }
    if dst.stat(to).await.is_ok() { return Err(FsError::Exists); }
    let items = walk(src, from, links, p).await?;
    // The names come from the source; the destination has rules of its own.
    let windows = dst.id().is_windows();
    for i in &items {
        let (Item::Dir(rel) | Item::File { rel, .. }) = i;
        let bad = rel.split('/').filter(|_| !rel.is_empty()).chain([crate::path::name(to)]).find(|n| !crate::path::is_valid_name(n, windows));
        if let Some(n) = bad { return Err(FsError::Other(format!("“{}” is not a possible file name there", n.escape_debug()))); }
    }
    p.total.fetch_add(items.iter().map(|i| if let Item::File { size, .. } = i { *size } else { 0 }).sum(), Ordering::Relaxed);
    let (mut created, mut hashes) = (Vec::new(), HashMap::new());
    let r = async {
        for i in &items {
            check(p)?;
            match i {
                Item::Dir(rel) => { dst.mkdir(&at(to, rel)).await?; created.push(i); }
                Item::File { rel, size, mode, .. } => {
                    let mut r = src.open_read(&at(from, rel)).await?;
                    let target = at(to, rel);
                    let mut w = dst.open_write_new(&target, *mode).await?;
                    created.push(i);
                    let mut hash = Sha256::new();
                    let mut buf = vec![0; 256 * 1024];
                    let mut n_total = 0;
                    loop {
                        check(p)?;
                        let n = r.read(&mut buf).await.map_err(FsError::from)?;
                        if n == 0 { break; }
                        w.write_all(&buf[..n]).await?;
                        hash.update(&buf[..n]);
                        n_total += n as u64;
                        // A file may grow while it is copied, but not without end.
                        if n_total > size.saturating_add(64 << 20) { return Err(FsError::Other(format!("{target} is much larger than stated"))); }
                        p.done.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    w.flush().await?;
                    w.shutdown().await?;
                    drop(w);
                    let got = dst.stat(&target).await?.size;
                    if got != n_total || n_total < *size {
                        return Err(FsError::Other(format!("{target} was not copied completely")));
                    }
                    hashes.insert(rel.clone(), hash.finalize().into());
                }
            }
        }
        Ok(())
    }.await;
    if r.is_err() { undo(dst, to, &created).await; }
    r.map(|()| Copied { items, hashes })
}

/// Removes what was copied, and nothing that others have added to it.
async fn undo(dst: &dyn Machine, to: &str, created: &[&Item]) {
    for i in created.iter().rev() {
        let _ = match i { Item::Dir(rel) => dst.remove_dir(&at(to, rel)).await, Item::File { rel, .. } => dst.remove_file(&at(to, rel)).await };
    }
}

/// Moves by renaming when possible. Otherwise copies, reads the copy back, and
/// deletes from the source only files whose content is still what arrived.
pub async fn relocate(src: Arc<dyn Machine>, from: &str, dst: Arc<dyn Machine>, to: &str, links: Links, p: &Progress) -> FsResult<()> {
    if !crate::path::is_valid_name(crate::path::name(to), dst.id().is_windows()) { return Err(FsError::Other("that is not a possible file name there".into())); }
    if src.id() == dst.id() {
        if inside(&*src, from, to).await? { return Err(FsError::Other("a folder cannot be put into itself".into())); }
        match src.rename(from, to).await {
            Err(FsError::Other(_)) => {} // for example across filesystems
            r => return r,
        }
    }
    let copied = copy_items(&*src, from, &*dst, to, links, p).await?;
    if links == Links::Leave { return Err(FsError::Other(format!("copied to {to}, but the original was kept, as links in it were left out"))); }
    remove_copied(&*src, from, copied, &*dst, to, links, p).await
}

/// Reads a file again, which must have this content.
async fn same(m: &dyn Machine, path: &str, want: &Hash, p: &Progress) -> FsResult<bool> {
    let (mut r, mut h, mut buf) = (m.open_read(path).await?, Sha256::new(), vec![0; 256 * 1024]);
    loop {
        check(p)?;
        let n = r.read(&mut buf).await?;
        if n == 0 { return Ok(Hash::from(h.finalize()) == *want); }
        h.update(&buf[..n]);
        p.done.fetch_add(n as u64, Ordering::Relaxed);
    }
}

async fn remove_copied(src: &dyn Machine, from: &str, copied: Copied, dst: &dyn Machine, to: &str, links: Links, p: &Progress) -> FsResult<()> {
    let kept = |why: &str| FsError::Other(format!("copied to {to}, but the original was kept: {why}"));
    let Copied { items, hashes } = copied;
    // Both sides are read once more.
    p.total.fetch_add(2 * items.iter().map(|i| if let Item::File { size, .. } = i { *size } else { 0 }).sum::<u64>(), Ordering::Relaxed);
    let files = |links: bool| items.iter().filter_map(move |i| match i { Item::File { rel, link, .. } if *link == links => Some(rel), _ => None });
    // Nothing is deleted before all of the copy is known to be there.
    let verify = async {
        for rel in files(false).chain(files(true)) {
            let t = at(to, rel);
            let e = |e: FsError| if p.cancel.load(Ordering::Relaxed) { e } else { kept(&format!("{t} could not be checked: {e}")) };
            dst.settle(&t).await.map_err(e)?;
            if !same(dst, &t, &hashes[rel], p).await.map_err(e)? { return Err(kept(&format!("{t} does not contain what was sent"))); }
        }
        let mut now = walk(src, from, links, p).await.map_err(|e| if p.cancel.load(Ordering::Relaxed) { e } else { kept(&e.to_string()) })?;
        let mut then: Vec<&Item> = items.iter().collect();
        then.sort();
        now.sort();
        if !now.iter().eq(then) { return Err(kept("it changed in the meantime")); }
        // Links are read while what they lead to is still there.
        for rel in files(true) {
            if !same(src, &at(from, rel), &hashes[rel], p).await? { return Err(kept(&format!("{rel} changed in the meantime"))); }
        }
        Ok(())
    }.await;
    if let Err(e) = verify {
        if p.cancel.load(Ordering::Relaxed) { undo(dst, to, &items.iter().collect::<Vec<_>>()).await; }
        return Err(e);
    }
    // From here on there is no way back, so cancelling has no effect.
    let p = Progress { total: 0.into(), done: 0.into(), cancel: false.into() };
    let rest = |rel: &str, why: String| FsError::Other(format!("copied to {to}, but not all of the original was deleted: {}: {why}", if rel.is_empty() { crate::path::name(from) } else { rel }));
    for rel in files(true) { src.remove_file(&at(from, rel)).await.map_err(|e| rest(rel, e.to_string()))?; }
    for rel in files(false) {
        let f = at(from, rel);
        if !same(src, &f, &hashes[rel], &p).await.map_err(|e| rest(rel, e.to_string()))? { return Err(rest(rel, "it changed in the meantime".into())); }
        src.remove_file(&f).await.map_err(|e| rest(rel, e.to_string()))?;
    }
    // Folders last, and only empty ones: something new keeps its place.
    for i in items.iter().rev() {
        if let Item::Dir(rel) = i { src.remove_dir(&at(from, rel)).await.map_err(|e| rest(rel, format!("{e}. Perhaps something new is in it")))?; }
    }
    Ok(())
}

fn check(p: &Progress) -> FsResult<()> {
    if p.cancel.load(Ordering::Relaxed) { Err(FsError::Other("cancelled".into())) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn copies_trees_and_picks_names() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| crate::path::from_native(&d.path().join(s));
        std::fs::create_dir_all(p("a/b")).unwrap();
        std::fs::write(p("a/b/f.txt"), vec![7u8; 700_000]).unwrap();
        let m: Arc<dyn Machine> = Arc::new(crate::local::LocalMachine::default());
        let pr = Progress::default();
        copy(m.clone(), &p("a"), m.clone(), &p("c"), Links::Refuse, &pr).await.unwrap();
        assert_eq!(std::fs::read(p("c/b/f.txt")).unwrap().len(), 700_000);
        assert_eq!(pr.fraction(), 1.0);
        assert_eq!(copy(m.clone(), &p("a"), m.clone(), &p("c"), Links::Refuse, &pr).await, Err(FsError::Exists));
        assert!(copy(m.clone(), &p("a"), m.clone(), &p("a/z"), Links::Refuse, &pr).await.is_err());
        assert_eq!(free_name(&*m, &p("a/b"), "f.txt").await.unwrap(), "f copy.txt");
        relocate(m.clone(), &p("a"), m.clone(), &p("moved"), Links::Refuse, &pr).await.unwrap();
        assert!(!d.path().join("a").exists());
        // By way of a link, a folder must not end up in itself either.
        #[cfg(unix)]
        {
            std::fs::create_dir(p("moved/in")).unwrap();
            std::os::unix::fs::symlink(p("moved/in"), p("way")).unwrap();
            assert!(relocate(m.clone(), &p("moved"), m.clone(), &p("way/x"), Links::Refuse, &pr).await.is_err());
            assert!(copy(m.clone(), &p("moved"), m.clone(), &p("way/x"), Links::Refuse, &pr).await.is_err());
        }
        assert!(d.path().join("moved/b/f.txt").exists());
        // The original is only deleted as long as it is what was copied.
        let items = copy_items(&*m, &p("moved"), &*m, &p("other"), Links::Refuse, &pr).await.unwrap();
        std::fs::write(p("moved/late"), "x").unwrap();
        let e = remove_copied(&*m, &p("moved"), items, &*m, &p("other"), Links::Refuse, &pr).await.unwrap_err();
        assert!(e.to_string().contains("changed"), "{e}");
        assert!(d.path().join("moved/late").exists() && d.path().join("moved/b/f.txt").exists());
        let items = copy_items(&*m, &p("moved"), &*m, &p("again"), Links::Refuse, &pr).await.unwrap();
        remove_copied(&*m, &p("moved"), items, &*m, &p("again"), Links::Refuse, &pr).await.unwrap();
        assert!(!d.path().join("moved").exists());
        std::fs::rename(p("again"), p("moved")).unwrap();
        pr.cancel.store(true, Ordering::Relaxed);
        assert!(copy(m.clone(), &p("moved"), m, &p("d"), Links::Refuse, &pr).await.is_err());
        assert!(!d.path().join("d").exists());
    }

    /// A machine that lies about names and sizes, as a hostile server may.
    struct Liar { id: MachineId, names: Vec<&'static str> }
    #[async_trait::async_trait]
    impl Machine for Liar {
        fn id(&self) -> &MachineId { &self.id }
        async fn stat(&self, p: &str) -> FsResult<Stat> { Ok(Stat { kind: if p == "/d" { Kind::Dir } else { Kind::File }, size: 0, mtime: 0, mode: None, uid: None, gid: None }) }
        async fn list(&self, _: &str) -> FsResult<Vec<Entry>> { Ok(self.names.iter().map(|n| Entry { name: n.to_string(), kind: Kind::File, symlink: false, size: 0 }).collect()) }
        async fn read(&self, _: &str, _: u64) -> FsResult<Vec<u8>> { unimplemented!() }
        async fn canonicalize(&self, p: &str) -> FsResult<String> { Ok(p.into()) }
        async fn home(&self) -> FsResult<String> { Ok("/".into()) }
        async fn create_new(&self, _: &str, _: &[u8], _: Option<u32>) -> FsResult<()> { unimplemented!() }
        async fn write_in_place(&self, _: &str, _: &[u8]) -> FsResult<()> { unimplemented!() }
        async fn rename(&self, _: &str, _: &str) -> FsResult<()> { unimplemented!() }
        async fn replace(&self, _: &str, _: &str) -> FsResult<bool> { unimplemented!() }
        async fn mkdir(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_file(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_dir(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_tree(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn open_read(&self, p: &str) -> FsResult<Reader> { Ok(if p.ends_with("endless") { Box::new(tokio::io::repeat(1)) } else { Box::new(&b"x"[..]) }) }
        async fn open_write_new(&self, _: &str, _: Option<u32>) -> FsResult<Writer> { unimplemented!() }
        async fn exec(&self, _: &Job) -> FsResult<ExecOutput> { unimplemented!() }
        async fn spawn(&self, _: &Job, _: tokio::sync::mpsc::Sender<ProcEvent>, _: tokio::sync::watch::Receiver<bool>) -> FsResult<()> { unimplemented!() }
    }

    #[tokio::test]
    async fn a_hostile_source_cannot_write_elsewhere_or_without_end() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| crate::path::from_native(&d.path().join(s));
        std::fs::create_dir_all(p("in/deep")).unwrap();
        let m: Arc<dyn Machine> = Arc::new(crate::local::LocalMachine::default());
        for bad in ["../../out", "..", "/out", "a/../../../out", "x/y", "", "a\0b"] {
            let liar: Arc<dyn Machine> = Arc::new(Liar { id: MachineId("bad".into()), names: vec!["fine", bad] });
            assert!(copy(liar.clone(), "/d", m.clone(), &p("in/deep/new"), Links::Follow, &Progress::default()).await.is_err(), "{bad:?}");
            assert!(relocate(liar, "/d", m.clone(), &p("in/deep/new"), Links::Leave, &Progress::default()).await.is_err());
            assert!(!d.path().join("out").exists() && !d.path().join("in/deep/new").exists());
            assert_eq!(std::fs::read_dir(p("in")).unwrap().count(), 1);
        }
        let liar: Arc<dyn Machine> = Arc::new(Liar { id: MachineId("bad".into()), names: vec!["endless"] });
        assert!(copy(liar, "/d", m, &p("big"), Links::Refuse, &Progress::default()).await.unwrap_err().to_string().contains("larger"));
        assert!(!d.path().join("big").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_do_not_carry_other_files_along() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| crate::path::from_native(&d.path().join(s));
        std::fs::create_dir_all(p("proj/sub")).unwrap();
        std::fs::write(p("secret"), "key").unwrap();
        std::fs::write(p("proj/real"), "text").unwrap();
        let link = |to: &str, at: &str| std::os::unix::fs::symlink(to, p(at)).unwrap();
        link("../real", "proj/sub/near");
        let m: Arc<dyn Machine> = Arc::new(crate::local::LocalMachine::default());
        let go = |from: &str, to: &str, l| { let (m, from, to) = (m.clone(), p(from), p(to)); async move { copy(m.clone(), &from, m, &to, l, &Progress::default()).await } };
        // Links that stay inside are no reason to ask.
        go("proj", "one", Links::Refuse).await.unwrap();
        assert_eq!(std::fs::read(p("one/sub/near")).unwrap(), b"text");
        link("../../secret", "proj/sub/notes.txt");
        link("/", "proj/root");
        link("nowhere", "proj/gone");
        let mut e = go("proj", "two", Links::Refuse).await.unwrap_err();
        if let FsError::Links(l) = &mut e { l.sort(); }
        assert_eq!(e, FsError::Links(vec!["gone".into(), "root".into(), "sub/notes.txt".into()]));
        assert!(!d.path().join("two").exists());
        go("proj", "two", Links::Leave).await.unwrap();
        assert!(d.path().join("two/real").exists() && d.path().join("two/sub/notes.txt").symlink_metadata().is_err() && d.path().join("two/root").symlink_metadata().is_err());
        // Folders are not even followed on request; files are.
        assert!(matches!(go("proj", "three", Links::Follow).await, Err(FsError::Links(l)) if !l.contains(&"sub/notes.txt".to_owned())));
        // Nor does a link that is copied by itself pass unnoticed.
        assert_eq!(go("proj/sub/notes.txt", "four", Links::Refuse).await, Err(FsError::Links(vec!["notes.txt".into()])));
        go("proj/sub/notes.txt", "four", Links::Follow).await.unwrap();
        assert_eq!(std::fs::read(p("four")).unwrap(), b"key");
    }

    use crate::fault::{Fault, Faulty};

    /// Moves a small tree away from a machine that misbehaves like this.
    async fn away(src: impl FnMut(&str, &str) -> Option<Fault> + Send + 'static, dst: impl FnMut(&str, &str) -> Option<Fault> + Send + 'static) -> (tempfile::TempDir, FsResult<()>) {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| crate::path::from_native(&d.path().join(s));
        std::fs::create_dir_all(p("a/sub")).unwrap();
        for (n, c) in [("a/one", "1111"), ("a/sub/two", "2222"), ("a/sub/three", "3333")] { std::fs::write(p(n), c).unwrap(); }
        let r = relocate(Arc::new(Faulty::new(src)), &p("a"), Arc::new(crate::fault::Named("there", Faulty::new(dst))), &p("b"), Links::Refuse, &Progress::default()).await;
        (d, r)
    }
    fn read(d: &tempfile::TempDir, n: &str) -> Option<String> { std::fs::read_to_string(d.path().join(n)).ok() }
    /// The same size and the same time, which is all that a server tells.
    fn sneak(path: &str, text: &str) {
        let t = std::fs::metadata(path).unwrap().modified().unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    #[tokio::test]
    async fn moving_deletes_only_what_has_arrived() {
        let (d, r) = away(|_, _| None, |_, _| None).await;
        r.unwrap();
        assert!(!d.path().join("a").exists());
        assert_eq!(["b/one", "b/sub/two", "b/sub/three"].map(|n| read(&d, n).unwrap()), ["1111", "2222", "3333"]);

        // A file changes after it was copied, without any visible sign.
        let mut lists = 0;
        let (d, r) = away(move |op, p| { if op == "list" && p.ends_with("/a") { lists += 1; if lists == 2 { sneak(&format!("{p}/sub/two"), "mine"); } } None }, |_, _| None).await;
        assert!(r.unwrap_err().to_string().contains("two: it changed"));
        assert_eq!(read(&d, "a/sub/two").as_deref(), Some("mine"));
        assert!(d.path().join("b/sub/two").exists());

        // What arrives is not what was sent.
        let (d, r) = away(|_, _| None, |op, p| { if op == "settle" && p.ends_with("three") { sneak(p, "bad!"); } None }).await;
        assert!(r.unwrap_err().to_string().contains("original was kept"));
        assert_eq!(["a/one", "a/sub/two", "a/sub/three"].map(|n| read(&d, n).unwrap()), ["1111", "2222", "3333"]);

        // It cannot be checked.
        let (d, r) = away(|_, _| None, |op, _| (op == "settle").then_some(Fault::Fail(FsError::Disconnected))).await;
        assert!(r.is_err());
        assert_eq!(std::fs::read_dir(d.path().join("a/sub")).unwrap().count(), 2);

        // Something new appears while files are being deleted.
        let (d, r) = away(|op, p| { if op == "remove" { std::fs::write(std::path::Path::new(p).with_file_name("new"), "new").unwrap(); } None }, |_, _| None).await;
        assert!(r.unwrap_err().to_string().contains("something new"));
        assert_eq!((read(&d, "a/sub/new").as_deref(), read(&d, "b/sub/two").as_deref()), (Some("new"), Some("2222")));

        // The connection is lost in the middle of it.
        let mut n = 0;
        let (d, r) = away(move |op, _| { n += (op == "remove") as i32; (n > 1).then_some(Fault::Fail(FsError::Disconnected)) }, |_, _| None).await;
        assert!(r.unwrap_err().to_string().contains("not all of the original"));
        for (n, c) in [("one", "1111"), ("sub/two", "2222"), ("sub/three", "3333")] { assert_eq!(read(&d, &format!("b/{n}")).as_deref(), Some(c)); }
    }

    #[tokio::test]
    async fn failed_copies_leave_what_others_put_there() {
        let (d, r) = away(|op, p| (op == "open" && p.ends_with("two")).then_some(Fault::Fail(FsError::PermissionDenied)), |op, p| { if op == "open_new" { std::fs::write(std::path::Path::new(p).with_file_name("theirs"), "x").unwrap(); } None }).await;
        assert!(r.is_err());
        assert_eq!(std::fs::read_dir(d.path().join("a/sub")).unwrap().count(), 2, "the original is untouched");
        assert!(read(&d, "b/theirs").is_some() && read(&d, "b/one").is_none(), "only the unfinished copy is gone");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_to_files_in_the_same_folder_can_be_moved() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s).to_str().unwrap().to_owned();
        std::fs::create_dir(p("a")).unwrap();
        std::fs::write(p("a/m"), "text").unwrap();
        std::os::unix::fs::symlink("m", p("a/z")).unwrap();
        std::os::unix::fs::symlink("z", p("a/b")).unwrap();
        relocate(Arc::new(Faulty::new(|_, _| None)), &p("a"), Arc::new(crate::local::LocalMachine::default()), &p("c"), Links::Refuse, &Progress::default()).await.unwrap();
        assert!(!d.path().join("a").exists());
        assert_eq!([read(&d, "c/m"), read(&d, "c/z"), read(&d, "c/b")], [Some("text".into()), Some("text".into()), Some("text".into())]);
    }
}
