//! Copying files and folders within and between machines.

use crate::machine::*;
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
enum Item { Dir(String), File { rel: String, size: u64, mode: Option<u32>, mtime: u64 } }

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
    let file = |rel: String, s: Stat| Item::File { rel, size: s.size, mode: s.mode, mtime: s.mtime };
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
    if top.kind != Kind::Dir { return Ok(vec![file(String::new(), top)]); }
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
                Kind::File => files.push(r),
                Kind::Other => return Err(FsError::Other(format!("{r} is not a regular file"))),
            }
        }
        items.push(Item::Dir(rel));
        for part in files.chunks(32) {
            check(p)?;
            let stats = futures::future::join_all(part.iter().map(|r| async move { src.stat(&at(from, r)).await })).await;
            for (r, s) in part.iter().zip(stats) { items.push(file(r.clone(), s?)); }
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

async fn copy_items(src: &dyn Machine, from: &str, dst: &dyn Machine, to: &str, links: Links, p: &Progress) -> FsResult<Vec<Item>> {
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
    let mut created = false;
    let r = async {
        for i in &items {
            check(p)?;
            match i {
                Item::Dir(rel) => { dst.mkdir(&at(to, rel)).await?; created = true; }
                Item::File { rel, size, mode, .. } => {
                    let mut r = src.open_read(&at(from, rel)).await?;
                    let target = at(to, rel);
                    let mut w = dst.open_write_new(&target, *mode).await?;
                    created = true;
                    let mut buf = vec![0; 256 * 1024];
                    let mut n_total = 0;
                    loop {
                        check(p)?;
                        let n = r.read(&mut buf).await.map_err(FsError::from)?;
                        if n == 0 { break; }
                        w.write_all(&buf[..n]).await?;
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
                }
            }
        }
        Ok(())
    }.await;
    if r.is_err() && created { let _ = dst.remove_tree(to).await; }
    r.map(|()| items)
}

/// Moves by renaming when possible. Otherwise copies, and deletes the source
/// only if it still is what was copied.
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

async fn remove_copied(src: &dyn Machine, from: &str, mut copied: Vec<Item>, dst: &dyn Machine, to: &str, links: Links, p: &Progress) -> FsResult<()> {
    let kept = |why: &str| FsError::Other(format!("copied to {to}, but the original was kept: {why}"));
    let mut now = match walk(src, from, links, p).await {
        Ok(v) => v,
        Err(e) if p.cancel.load(Ordering::Relaxed) => { let _ = dst.remove_tree(to).await; return Err(e); }
        Err(e) => return Err(kept(&e.to_string())),
    };
    copied.sort();
    now.sort();
    if now != copied { return Err(kept("it changed in the meantime")); }
    src.remove_tree(from).await.map_err(|e| FsError::Other(format!("copied to {to}, but the original could not be deleted: {e}")))
}

fn check(p: &Progress) -> FsResult<()> {
    if p.cancel.load(Ordering::Relaxed) { Err(FsError::Other("cancelled".into())) } else { Ok(()) }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn copies_trees_and_picks_names() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s).to_str().unwrap().to_owned();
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
        std::fs::create_dir(p("moved/in")).unwrap();
        std::os::unix::fs::symlink(p("moved/in"), p("way")).unwrap();
        assert!(relocate(m.clone(), &p("moved"), m.clone(), &p("way/x"), Links::Refuse, &pr).await.is_err());
        assert!(copy(m.clone(), &p("moved"), m.clone(), &p("way/x"), Links::Refuse, &pr).await.is_err());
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
        async fn remove_tree(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn open_read(&self, p: &str) -> FsResult<Reader> { Ok(if p.ends_with("endless") { Box::new(tokio::io::repeat(1)) } else { Box::new(&b"x"[..]) }) }
        async fn open_write_new(&self, _: &str, _: Option<u32>) -> FsResult<Writer> { unimplemented!() }
        async fn exec(&self, _: &Job) -> FsResult<ExecOutput> { unimplemented!() }
        async fn spawn(&self, _: &Job, _: tokio::sync::mpsc::Sender<ProcEvent>, _: tokio::sync::watch::Receiver<bool>) -> FsResult<()> { unimplemented!() }
    }

    #[tokio::test]
    async fn a_hostile_source_cannot_write_elsewhere_or_without_end() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s).to_str().unwrap().to_owned();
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

    #[tokio::test]
    async fn links_do_not_carry_other_files_along() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s).to_str().unwrap().to_owned();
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
}
