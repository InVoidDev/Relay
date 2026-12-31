//! The machine Relay itself runs on.

use crate::machine::*;
use async_trait::async_trait;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

#[derive(Default)]
pub struct LocalMachine {
    id: MachineId,
}


fn to_stat(m: &std::fs::Metadata) -> Stat {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    #[cfg(unix)]
    let (mode, uid, gid) = {
        use std::os::unix::fs::MetadataExt;
        (Some(m.mode() & 0o7777), Some(m.uid()), Some(m.gid()))
    };
    #[cfg(not(unix))]
    let (mode, uid, gid) = (None, None, None);
    Stat { kind: kind_of(m.file_type()), size: m.len(), mtime, mode, uid, gid }
}

fn kind_of(t: std::fs::FileType) -> Kind {
    if t.is_dir() {
        Kind::Dir
    } else if t.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

fn new_file_options(mode: Option<u32>) -> tokio::fs::OpenOptions {
    let mut o = tokio::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(m) = mode {
        // Never briefly wider than the final mode.
        o.mode(m & 0o7777);
    }
    #[cfg(not(unix))]
    let _ = mode;
    o
}

#[cfg(unix)]
async fn apply_mode(path: &str, mode: Option<u32>) -> FsResult<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(m) = mode {
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(m & 0o7777)).await?;
    }
    Ok(())
}
#[cfg(not(unix))]
async fn apply_mode(_: &str, _: Option<u32>) -> FsResult<()> {
    Ok(())
}

/// The interpreter for scripts: `sh` where it exists, `cmd` on plain Windows.
fn shell(script: &str) -> tokio::process::Command {
    let mut c;
    if cfg!(windows) {
        c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(script);
    } else {
        c = tokio::process::Command::new("sh");
        c.arg("-c").arg(script);
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    c.process_group(0);
    c.kill_on_drop(true);
    c
}

#[async_trait]
impl Machine for LocalMachine {
    fn id(&self) -> &MachineId {
        &self.id
    }

    async fn stat(&self, path: &str) -> FsResult<Stat> {
        Ok(to_stat(&tokio::fs::metadata(path).await?))
    }

    async fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            for e in std::fs::read_dir(path)? {
                let e = e?;
                let t = e.file_type()?;
                let symlink = t.is_symlink();
                // Dangling links are still listed, as plain "other" entries.
                let meta = if symlink { std::fs::metadata(e.path()) } else { e.metadata() };
                let (kind, size) = meta.map_or((Kind::Other, 0), |m| (kind_of(m.file_type()), m.len()));
                out.push(Entry { name: e.file_name().to_string_lossy().into_owned(), kind, symlink, size });
            }
            sort_entries(&mut out);
            Ok(out)
        })
        .await
        .map_err(FsError::other)?
    }

    async fn read(&self, path: &str) -> FsResult<Vec<u8>> {
        Ok(tokio::fs::read(path).await?)
    }

    async fn canonicalize(&self, path: &str) -> FsResult<String> {
        Ok(crate::path::from_native(&tokio::fs::canonicalize(path).await?))
    }

    async fn home(&self) -> FsResult<String> {
        dirs::home_dir().map(|p| crate::path::from_native(&p)).ok_or(FsError::NotFound)
    }

    async fn create_new(&self, path: &str, data: &[u8], mode: Option<u32>) -> FsResult<()> {
        let mut f = new_file_options(mode).open(path).await?;
        f.write_all(data).await?;
        f.sync_all().await?;
        drop(f);
        apply_mode(path, mode).await
    }

    async fn write_in_place(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let mut f = tokio::fs::OpenOptions::new().write(true).truncate(true).open(path).await?;
        f.write_all(data).await?;
        f.sync_all().await?;
        Ok(())
    }

    async fn rename(&self, from: &str, to: &str) -> FsResult<()> {
        // A case-only rename targets the same file on case-insensitive disks.
        let same_file = cfg!(any(windows, target_os = "macos")) && from.eq_ignore_ascii_case(to);
        if !same_file && tokio::fs::symlink_metadata(to).await.is_ok() {
            return Err(FsError::Exists);
        }
        Ok(tokio::fs::rename(from, to).await?)
    }

    async fn replace(&self, from: &str, to: &str) -> FsResult<bool> {
        tokio::fs::rename(from, to).await?;
        Ok(true)
    }

    async fn mkdir(&self, path: &str) -> FsResult<()> {
        Ok(tokio::fs::create_dir(path).await?)
    }

    async fn remove_file(&self, path: &str) -> FsResult<()> {
        Ok(tokio::fs::remove_file(path).await?)
    }

    async fn remove_tree(&self, path: &str) -> FsResult<()> {
        if tokio::fs::symlink_metadata(path).await?.is_dir() {
            Ok(tokio::fs::remove_dir_all(path).await?)
        } else {
            self.remove_file(path).await
        }
    }

    async fn open_read(&self, path: &str) -> FsResult<Reader> {
        Ok(Box::new(tokio::fs::File::open(path).await?))
    }

    async fn open_write_new(&self, path: &str, mode: Option<u32>) -> FsResult<Writer> {
        Ok(Box::new(new_file_options(mode).open(path).await?))
    }

    async fn exec(&self, script: &str) -> FsResult<ExecOutput> {
        let out = shell(script).output().await?;
        Ok(ExecOutput { code: out.status.code(), stdout: out.stdout, stderr: out.stderr })
    }

    async fn spawn(
        &self,
        script: &str,
        out: mpsc::Sender<ProcEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> FsResult<()> {
        let mut child = shell(script).spawn()?;
        let pid = child.id();
        let pump = |mut r: Box<dyn tokio::io::AsyncRead + Send + Unpin>, tx: mpsc::Sender<ProcEvent>| {
            tokio::spawn(async move {
                let mut buf = vec![0; 16 * 1024];
                while let Ok(n) = r.read(&mut buf).await {
                    if n == 0 || tx.send(ProcEvent::Output(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
            })
        };
        let a = pump(Box::new(child.stdout.take().unwrap()), out.clone());
        let b = pump(Box::new(child.stderr.take().unwrap()), out.clone());
        let status = tokio::select! {
            s = child.wait() => s?,
            _ = cancelled_by(&mut cancel) => {
                terminate_group(pid, false);
                match tokio::time::timeout(std::time::Duration::from_secs(2), child.wait()).await {
                    Ok(s) => s?,
                    Err(_) => { terminate_group(pid, true); child.wait().await? }
                }
            }
        };
        // A daemonised grandchild may hold the pipes open; do not wait for it.
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            let _ = a.await;
            let _ = b.await;
        })
        .await;
        let _ = out.send(ProcEvent::Exit(status.code())).await;
        Ok(())
    }
}

/// Stops the command and everything it started.
fn terminate_group(pid: Option<u32>, force: bool) {
    let Some(pid) = pid else { return };
    #[cfg(unix)]
    unsafe {
        // SAFETY: plain syscall; the group was created by `process_group(0)`.
        libc::kill(-(pid as i32), if force { libc::SIGKILL } else { libc::SIGTERM });
    }
    #[cfg(windows)]
    {
        let mut c = std::process::Command::new("taskkill");
        c.args(["/T", "/PID", &pid.to_string()]);
        if force {
            c.arg("/F");
        }
        let _ = c.output();
    }
}
