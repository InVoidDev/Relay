//! Saving without ever clobbering someone else's changes.

use crate::machine::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

/// How much larger than ours another version may be to be looked at. Without
/// a limit, a server could fill the memory of this computer.
const SLACK: u64 = 512 << 20;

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
pub async fn save(m: &dyn Machine, path: &str, expect: Expect, data: &[u8]) -> FsResult<Saved> {
    // Write through symlinks instead of replacing the link with a file.
    let target = match m.canonicalize(path).await {
        Ok(p) => p,
        Err(FsError::Disconnected) => return Err(FsError::Disconnected),
        // OpenSSH canonicalises missing files; other servers may refuse.
        Err(_) => path.to_owned(),
    };
    let current = match m.stat(&target).await {
        Ok(s) => Some(s),
        Err(FsError::NotFound) => None,
        Err(e) => return Err(e),
    };
    let (stat, expected) = match (current, &expect) {
        (None, Expect::Version(..)) => return Ok(Saved::Deleted),
        (Some(_), Expect::Absent) => return Ok(Saved::Exists),
        (None, Expect::Absent) => {
            return match m.create_new(&target, data, None).await {
                Ok(()) => finish(m, &target, data).await,
                Err(FsError::Exists) => Ok(Saved::Exists),
                Err(e) => Err(e),
            };
        }
        (Some(s), Expect::Version(h, n)) => (s, (*h, SLACK.saturating_add(*n).saturating_add(data.len() as u64))),
    };
    if stat.kind != Kind::File {
        return Err(FsError::Other("not a regular file".into()));
    }
    if let Some(conflict) = check(m, &target, &expected, data).await? {
        return Ok(conflict);
    }

    // Preferred path: a complete temporary sibling, atomically renamed over
    // the original, so an interrupted save can never leave a truncated file.
    let tmp = temp_sibling(&target);
    match m.create_new(&tmp, data, stat.mode).await {
        Ok(()) => {
            let keeps_owner = match m.stat(&tmp).await {
                Ok(t) => t.size == data.len() as u64 && (t.uid, t.gid) == (stat.uid, stat.gid) && t.mode == stat.mode,
                Err(FsError::Disconnected) => return Err(FsError::Disconnected),
                Err(_) => false,
            };
            if keeps_owner {
                // Narrow the window between the check and the rename.
                match check(m, &target, &expected, data).await {
                    Ok(None) => {}
                    Ok(Some(conflict)) => {
                        let _ = m.remove_file(&tmp).await;
                        return Ok(conflict);
                    }
                    Err(e) => {
                        let _ = m.remove_file(&tmp).await;
                        return Err(e);
                    }
                }
                match m.replace(&tmp, &target).await {
                    Ok(true) => return finish(m, &target, data).await,
                    Err(FsError::Disconnected) => return Err(FsError::Disconnected),
                    _ => {}
                }
            }
            let _ = m.remove_file(&tmp).await;
        }
        Err(FsError::Disconnected) => return Err(FsError::Disconnected),
        // For example a writable file in a directory we may not write to.
        Err(_) => {
            let _ = m.remove_file(&tmp).await;
        }
    }

    // Fallback that keeps ownership, permissions and the inode. The caller
    // records the previous content in local history first.
    if let Some(conflict) = check(m, &target, &expected, data).await? {
        return Ok(conflict);
    }
    m.write_in_place(&target, data).await?;
    finish(m, &target, data).await
}

/// `None` when the file is still the expected version.
async fn check(m: &dyn Machine, path: &str, (expected, limit): &(Hash, u64), ours: &[u8]) -> FsResult<Option<Saved>> {
    match load(m, path, *limit).await {
        Ok(l) if l.base.hash == *expected => Ok(None),
        // Someone, possibly an earlier attempt of ours whose confirmation was
        // lost with the connection, already wrote exactly this content.
        Ok(l) if l.data == ours => Ok(Some(Saved::Ok(l.base))),
        Ok(l) => Ok(Some(Saved::Conflict(l))),
        Err(FsError::NotFound) => Ok(Some(Saved::Deleted)),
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

fn temp_sibling(path: &str) -> String {
    let dir = crate::path::parent(path).unwrap_or("");
    let name: String = crate::path::name(path).chars().take(60).collect();
    crate::path::join(dir, &format!(".{name}.relay-{:08x}", rand::random::<u32>()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::local::LocalMachine;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    async fn save_v(m: &LocalMachine, p: &str, base: &[u8], new: &[u8]) -> Saved {
        save(m, p, Expect::Version(hash(base), base.len() as u64), new).await.unwrap()
    }

    #[tokio::test]
    async fn saves_atomically_and_keeps_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("run.sh");
        std::fs::write(&p, "one").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o751)).unwrap();
        let ps = p.to_str().unwrap();
        assert!(matches!(save_v(&LocalMachine::default(), ps, b"one", b"two").await, Saved::Ok(_)));
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(p.metadata().unwrap().mode() & 0o777, 0o751);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "temporary file left behind");
    }

    #[tokio::test]
    async fn detects_same_size_same_mtime_change() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        std::fs::write(&p, "one").unwrap();
        let t = p.metadata().unwrap().modified().unwrap();
        std::fs::write(&p, "two").unwrap();
        std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        let r = save_v(&LocalMachine::default(), p.to_str().unwrap(), b"one", b"mine").await;
        assert!(matches!(r, Saved::Conflict(l) if l.data == b"two"));
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
    }

    #[tokio::test]
    async fn writes_through_symlinks_and_unwritable_dirs() {
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let real = sub.join("real");
        std::fs::write(&real, "one").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let m = LocalMachine::default();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = save_v(&m, link.to_str().unwrap(), b"one", b"two").await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(r, Saved::Ok(_)));
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read(&real).unwrap(), b"two");
    }

    #[tokio::test]
    async fn missing_and_existing_targets() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a");
        let ps = p.to_str().unwrap();
        let m = LocalMachine::default();
        assert!(matches!(save_v(&m, ps, b"", b"x").await, Saved::Deleted));
        assert!(matches!(save(&m, ps, Expect::Absent, b"x").await.unwrap(), Saved::Ok(_)));
        assert!(matches!(save(&m, ps, Expect::Absent, b"y").await.unwrap(), Saved::Exists));
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
    }
}
