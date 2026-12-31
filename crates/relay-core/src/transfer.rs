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

enum Item { Dir(String), File { rel: String, size: u64, mode: Option<u32> } }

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
    if src.id() == dst.id() && crate::path::is_within(to, from) {
        return Err(FsError::Other("cannot copy a folder into itself".into()));
    }
    if dst.stat(to).await.is_ok() { return Err(FsError::Exists); }
    let top = src.stat(from).await?;
    let mut items = Vec::new();
    if top.kind == Kind::Dir {
        let mut stack = vec![String::new()];
        while let Some(rel) = stack.pop() {
            check(p)?;
            let abs = if rel.is_empty() { from.to_owned() } else { crate::path::join(from, &rel) };
            items.push(Item::Dir(rel.clone()));
            for e in src.list(&abs).await? {
                let r = if rel.is_empty() { e.name.clone() } else { crate::path::join(&rel, &e.name) };
                match e.kind {
                    // Following directory links could loop or escape the tree.
                    Kind::Dir if e.symlink => return Err(FsError::Other(format!("{r} is a link to a folder, which cannot be copied"))),
                    Kind::Dir => stack.push(r),
                    Kind::File => {
                        p.total.fetch_add(e.size, Ordering::Relaxed);
                        let mode = src.stat(&crate::path::join(from, &r)).await?.mode;
                        items.push(Item::File { rel: r, size: e.size, mode });
                    }
                    Kind::Other => return Err(FsError::Other(format!("{r} is not a regular file"))),
                }
            }
        }
    } else {
        p.total.fetch_add(top.size, Ordering::Relaxed);
        items.push(Item::File { rel: String::new(), size: top.size, mode: top.mode });
    }
    let mut created = false;
    let r = async {
        for i in &items {
            check(p)?;
            let at = |base: &str, rel: &str| if rel.is_empty() { base.to_owned() } else { crate::path::join(base, rel) };
            match i {
                Item::Dir(rel) => { dst.mkdir(&at(to, rel)).await?; created = true; }
                Item::File { rel, size, mode } => {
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
    r
}

/// Moves by renaming when possible, or else copies, then deletes the source.
pub async fn relocate(src: Arc<dyn Machine>, from: &str, dst: Arc<dyn Machine>, to: &str, p: &Progress) -> FsResult<()> {
    if src.id() == dst.id() {
        match src.rename(from, to).await {
            Err(FsError::Other(_)) => {} // for example across filesystems
            r => return r,
        }
    }
    copy(src.clone(), from, dst, to, p).await?;
    src.remove_tree(from).await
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
        pr.cancel.store(true, Ordering::Relaxed);
        assert!(copy(m.clone(), &p("moved"), m, &p("d"), &pr).await.is_err());
        assert!(!d.path().join("d").exists());
    }
}
