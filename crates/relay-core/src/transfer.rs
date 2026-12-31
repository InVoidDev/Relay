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

/// Everything below `from`, folders before their contents.
async fn walk(src: &dyn Machine, from: &str, p: &Progress) -> FsResult<Vec<Item>> {
    let file = |rel: String, s: Stat| Item::File { rel, size: s.size, mode: s.mode, mtime: s.mtime };
    let top = src.stat(from).await?;
    if top.kind != Kind::Dir { return Ok(vec![file(String::new(), top)]); }
    let (mut items, mut stack) = (Vec::new(), vec![String::new()]);
    while let Some(rel) = stack.pop() {
        check(p)?;
        let mut files = Vec::new();
        for e in src.list(&at(from, &rel)).await? {
            let r = at(&rel, &e.name);
            let r = if rel.is_empty() { e.name.clone() } else { r };
            match e.kind {
                // Following directory links could loop or escape the tree.
                Kind::Dir if e.symlink => return Err(FsError::Other(format!("{r} is a link to a folder, which cannot be copied"))),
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
    }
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
pub async fn copy(src: Arc<dyn Machine>, from: &str, dst: Arc<dyn Machine>, to: &str, p: &Progress) -> FsResult<()> {
    copy_items(&*src, from, &*dst, to, p).await.map(|_| ())
}

async fn copy_items(src: &dyn Machine, from: &str, dst: &dyn Machine, to: &str, p: &Progress) -> FsResult<Vec<Item>> {
    if src.id() == dst.id() && inside(src, from, to).await? {
        return Err(FsError::Other("a folder cannot be put into itself".into()));
    }
    if dst.stat(to).await.is_ok() { return Err(FsError::Exists); }
    let items = walk(src, from, p).await?;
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
pub async fn relocate(src: Arc<dyn Machine>, from: &str, dst: Arc<dyn Machine>, to: &str, p: &Progress) -> FsResult<()> {
    if src.id() == dst.id() {
        if inside(&*src, from, to).await? { return Err(FsError::Other("a folder cannot be put into itself".into())); }
        match src.rename(from, to).await {
            Err(FsError::Other(_)) => {} // for example across filesystems
            r => return r,
        }
    }
    let copied = copy_items(&*src, from, &*dst, to, p).await?;
    remove_copied(&*src, from, copied, &*dst, to, p).await
}

async fn remove_copied(src: &dyn Machine, from: &str, mut copied: Vec<Item>, dst: &dyn Machine, to: &str, p: &Progress) -> FsResult<()> {
    let kept = |why: &str| FsError::Other(format!("copied to {to}, but the original was kept: {why}"));
    let mut now = match walk(src, from, p).await {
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
        copy(m.clone(), &p("a"), m.clone(), &p("c"), &pr).await.unwrap();
        assert_eq!(std::fs::read(p("c/b/f.txt")).unwrap().len(), 700_000);
        assert_eq!(pr.fraction(), 1.0);
        assert_eq!(copy(m.clone(), &p("a"), m.clone(), &p("c"), &pr).await, Err(FsError::Exists));
        assert!(copy(m.clone(), &p("a"), m.clone(), &p("a/z"), &pr).await.is_err());
        assert_eq!(free_name(&*m, &p("a/b"), "f.txt").await.unwrap(), "f copy.txt");
        relocate(m.clone(), &p("a"), m.clone(), &p("moved"), &pr).await.unwrap();
        assert!(!d.path().join("a").exists());
        // By way of a link, a folder must not end up in itself either.
        std::fs::create_dir(p("moved/in")).unwrap();
        std::os::unix::fs::symlink(p("moved/in"), p("way")).unwrap();
        assert!(relocate(m.clone(), &p("moved"), m.clone(), &p("way/x"), &pr).await.is_err());
        assert!(copy(m.clone(), &p("moved"), m.clone(), &p("way/x"), &pr).await.is_err());
        assert!(d.path().join("moved/b/f.txt").exists());
        // The original is only deleted as long as it is what was copied.
        let items = copy_items(&*m, &p("moved"), &*m, &p("other"), &pr).await.unwrap();
        std::fs::write(p("moved/late"), "x").unwrap();
        let e = remove_copied(&*m, &p("moved"), items, &*m, &p("other"), &pr).await.unwrap_err();
        assert!(e.to_string().contains("changed"), "{e}");
        assert!(d.path().join("moved/late").exists() && d.path().join("moved/b/f.txt").exists());
        let items = copy_items(&*m, &p("moved"), &*m, &p("again"), &pr).await.unwrap();
        remove_copied(&*m, &p("moved"), items, &*m, &p("again"), &pr).await.unwrap();
        assert!(!d.path().join("moved").exists());
        std::fs::rename(p("again"), p("moved")).unwrap();
        pr.cancel.store(true, Ordering::Relaxed);
        assert!(copy(m.clone(), &p("moved"), m, &p("d"), &pr).await.is_err());
        assert!(!d.path().join("d").exists());
    }
}
