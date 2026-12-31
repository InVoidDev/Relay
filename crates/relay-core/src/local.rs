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

/// Turns a job into a process. Programs are looked up in `PATH` only, never in
/// the folder they are to work in, and start without a shell.
fn command(j: &Job) -> tokio::process::Command {
    let mut c;
    match &j.what {
        #[cfg(windows)]
        What::Script(s) => {
            c = tokio::process::Command::new("cmd");
            // `cmd` has quoting rules of its own; it gets the text as it is.
            c.raw_arg(format!("/D /V:OFF /S /C \"{s}\""));
        }
        #[cfg(not(windows))]
        What::Script(_) => { c = tokio::process::Command::new("sh"); c.arg("-c").arg(j.to_sh()); }
        #[cfg(not(windows))]
        What::Program(..) if !j.before.is_empty() => { c = tokio::process::Command::new("sh"); c.arg("-c").arg(j.to_sh()); }
        What::Program(p, args) => { c = tokio::process::Command::new(p); c.args(args); }
    }
    if let Some(d) = &j.dir { c.current_dir(d); }
    c.envs(j.env.iter().map(|(k, v)| (k, v)));
    #[cfg(windows)]
    {
        // Neither `cmd` nor what it starts may prefer programs that lie in a project.
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
        c.creation_flags(0x0800_0000); // no console window
    }
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    c.process_group(0);
    c.kill_on_drop(true);
    c
}

/// The full path of a program, as Windows would find it in `PATH`.
#[cfg(windows)]
pub fn find_program(name: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).filter(|d| d.is_absolute()).map(|d| d.join(format!("{name}.exe"))).find(|p| p.is_file())
}

fn too_large(limit: usize) -> FsError { FsError::Other(format!("a command wrote more than {} MB and was stopped", limit >> 20)) }

/// Opens `path`, which must be canonical and below the canonical `root`,
/// without following any link that has appeared since.
#[cfg(unix)]
fn open_below(root: &str, path: &str) -> std::io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    let mut at: OwnedFd = std::fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(root)?.into();
    let parts: Vec<&str> = crate::path::relative(path, root).split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let name = std::ffi::CString::new(*part)?;
        let dir = if i + 1 < parts.len() { libc::O_DIRECTORY } else { 0 };
        // A pipe must not block the reader for ever.
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | dir;
        // SAFETY: `at` is open, `name` ends with a zero, and the result is owned by nobody else.
        at = unsafe {
            let fd = libc::openat(at.as_raw_fd(), name.as_ptr(), flags);
            if fd < 0 { return Err(std::io::Error::last_os_error()); }
            OwnedFd::from_raw_fd(fd)
        };
    }
    Ok(at.into())
}

/// Opens `path` and refuses if the file turns out to be outside of `root`.
#[cfg(windows)]
fn open_below(root: &str, path: &str) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" { fn GetFinalPathNameByHandleW(file: *mut std::ffi::c_void, path: *mut u16, len: u32, flags: u32) -> u32; }
    let f = std::fs::File::open(path)?;
    let mut b = vec![0u16; 32768];
    // SAFETY: the handle is open and the buffer as long as stated.
    let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle().cast(), b.as_mut_ptr(), b.len() as u32, 0) } as usize;
    if n == 0 || n >= b.len() { return Err(std::io::Error::last_os_error()); }
    let real = crate::path::from_native(std::path::Path::new(&String::from_utf16_lossy(&b[..n])));
    if !crate::path::is_within(&real.to_lowercase(), &root.to_lowercase()) { return Err(std::io::ErrorKind::PermissionDenied.into()); }
    Ok(f)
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

    async fn read(&self, path: &str, limit: u64) -> FsResult<Vec<u8>> {
        read_all(tokio::fs::File::open(path).await?, limit).await
    }

    async fn read_below(&self, root: &str, path: &str, limit: u64) -> FsResult<(String, Vec<u8>)> {
        let (root, at) = (self.canonicalize(root).await?, self.canonicalize(path).await?);
        if !crate::path::is_within(&at, &root) { return Err(FsError::PermissionDenied); }
        let to = at.clone();
        let f = tokio::task::spawn_blocking(move || open_below(&root, &to)).await.map_err(FsError::other)??;
        if !f.metadata()?.is_file() { return Err(FsError::PermissionDenied); }
        Ok((at, read_all(tokio::fs::File::from_std(f), limit).await?))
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

    async fn exec(&self, job: &Job) -> FsResult<ExecOutput> {
        let mut child = command(job).spawn()?;
        let pid = child.id();
        let (mut out, mut err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (limit, mut o) = (job.limit, ExecOutput::default());
        let work = async {
            tokio::try_join!(take(&mut out, &mut o.stdout, limit), take(&mut err, &mut o.stderr, limit))?;
            o.code = child.wait().await?.code();
            Ok(())
        };
        let r = tokio::time::timeout(job.time, work).await.unwrap_or_else(|_| Err(FsError::Other(format!("a command did not finish within {} s and was stopped", job.time.as_secs()))));
        if r.is_err() { terminate_group(pid, true); }
        r.map(|()| o)
    }

    async fn spawn(
        &self,
        job: &Job,
        out: mpsc::Sender<ProcEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> FsResult<()> {
        let mut child = command(job).spawn()?;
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

async fn read_all(f: tokio::fs::File, limit: u64) -> FsResult<Vec<u8>> {
    let mut v = Vec::new();
    f.take(limit.saturating_add(1)).read_to_end(&mut v).await?;
    if v.len() as u64 > limit { Err(FsError::TooLarge(v.len() as u64)) } else { Ok(v) }
}

/// Reads to the end, but no more than `limit` bytes.
async fn take(r: &mut (impl tokio::io::AsyncRead + Unpin), v: &mut Vec<u8>, limit: usize) -> FsResult<()> {
    r.take(limit as u64 + 1).read_to_end(v).await?;
    if v.len() > limit { Err(too_large(limit)) } else { Ok(()) }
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
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("taskkill");
        c.creation_flags(0x0800_0000);
        c.args(["/T", "/PID", &pid.to_string()]);
        if force {
            c.arg("/F");
        }
        let _ = c.output();
    }
}
