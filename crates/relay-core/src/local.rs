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

/// Whether a link leads to a computer in the network, by itself or by way of
/// others. Windows would sign in there as soon as the link is followed.
#[cfg(any(windows, test))]
pub fn calls_out(p: &std::path::Path) -> bool {
    let mut p = p.to_path_buf();
    for _ in 0..32 {
        let Ok(to) = std::fs::read_link(&p) else { return false };
        if crate::path::is_network(&to.to_string_lossy()) { return true; }
        p = p.parent().map(|d| d.join(&to)).unwrap_or(to);
    }
    true
}

/// The same for every folder between `root`, which the user has opened, and `path`.
#[cfg(any(windows, test))]
fn calls_out_below(root: &str, path: &str) -> bool {
    let mut at = std::path::PathBuf::from(root);
    crate::path::is_within(path, root) && crate::path::relative(path, root).split('/').filter(|p| !p.is_empty()).any(|p| { at.push(p); calls_out(&at) })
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

/// Whether two names are one file whose name differs only in upper and lower
/// case, on a disk that takes them for equal.
#[cfg(unix)]
fn only_case(from: &str, to: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &str| std::fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let name = crate::path::name(to);
    from != to && from.to_lowercase() == to.to_lowercase() && id(from).is_some() && id(from) == id(to)
        // Two names of one file would both be listed.
        && std::fs::read_dir(crate::path::parent(to).unwrap_or("/")).is_ok_and(|mut d| !d.any(|e| e.is_ok_and(|e| e.file_name() == name)))
}

/// Gives a file a name that nothing has yet, without a moment in which
/// something that appears there could be replaced.
#[cfg(unix)]
fn rename_new(from: &str, to: &str) -> std::io::Result<()> {
    if only_case(from, to) { return std::fs::rename(from, to); }
    match rename_exclusive(from, to) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP)) => rename_linked(from, to),
        r => r,
    }
}

/// The same for file systems without such an operation.
#[cfg(unix)]
fn rename_linked(from: &str, to: &str) -> std::io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() { return Err(std::io::ErrorKind::AlreadyExists.into()); }
    // A folder never replaces anything but an empty folder.
    if std::fs::symlink_metadata(from)?.is_dir() { return std::fs::rename(from, to); }
    match std::fs::hard_link(from, to) {
        Ok(()) => std::fs::remove_file(from),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        // Not even links, as on FAT. Only here a moment remains.
        Err(_) => std::fs::rename(from, to),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_exclusive(from: &str, to: &str) -> std::io::Result<()> {
    let (f, t) = (std::ffi::CString::new(from)?, std::ffi::CString::new(to)?);
    // SAFETY: both paths end with a zero. A plain system call, as older C libraries lack the function.
    #[cfg(target_os = "linux")]
    let r = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, f.as_ptr(), libc::AT_FDCWD, t.as_ptr(), 1u32 /* RENAME_NOREPLACE */) };
    // SAFETY: both paths end with a zero.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn rename_exclusive(_: &str, _: &str) -> std::io::Result<()> { Err(std::io::Error::from_raw_os_error(libc::ENOSYS)) }

#[cfg(unix)]
fn rename_over(from: &str, to: &str) -> std::io::Result<()> {
    std::fs::rename(from, to)?;
    // So that the new name, too, survives a loss of power.
    if let Some(d) = crate::path::parent(to).and_then(|d| std::fs::File::open(d).ok()) { let _ = d.sync_all(); }
    Ok(())
}

#[cfg(windows)]
mod win {
    use std::io::{Error, Result};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        fn ReplaceFileW(replaced: *const u16, replacement: *const u16, backup: *const u16, flags: u32, a: *mut std::ffi::c_void, b: *mut std::ffi::c_void) -> i32;
    }
    /// With the prefix that allows long paths where one is needed.
    fn wide(p: &str) -> Vec<u16> {
        let mut p = p.replace('/', "\\");
        if p.len() > 240 && p.as_bytes().get(1) == Some(&b':') { p = format!("\\\\?\\{p}"); }
        std::ffi::OsStr::new(&p).encode_wide().chain([0]).collect()
    }
    /// Fails if the new name is taken; one that differs only in case is not.
    pub fn move_new(from: &str, to: &str) -> Result<()> {
        // SAFETY: both paths end with a zero. 8 means to wait until it is on the disk.
        if unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 8) } != 0 { Ok(()) } else { Err(Error::last_os_error()) }
    }
    /// Keeps the access list, attributes and streams of the replaced file.
    pub fn replace(from: &str, to: &str) -> Result<()> {
        // With a name for the old file, no failure can leave neither of both.
        let aside = format!("{to}.relay-{:08x}", rand::random::<u32>());
        // SAFETY: all paths end with a zero.
        let ok = unsafe { ReplaceFileW(wide(to).as_ptr(), wide(from).as_ptr(), wide(&aside).as_ptr(), 0, null_mut(), null_mut()) } != 0;
        let e = Error::last_os_error();
        if ok { let _ = std::fs::remove_file(&aside); return Ok(()); }
        if std::fs::symlink_metadata(&aside).is_ok() && std::fs::symlink_metadata(to).is_err() { move_new(&aside, to)?; }
        // Unknown to this disk or share: a plain replacement is as atomic.
        if matches!(e.raw_os_error(), Some(1 | 50 | 87 | 120)) { return std::fs::rename(from, to); }
        Err(e)
    }
}
#[cfg(windows)]
fn rename_new(from: &str, to: &str) -> std::io::Result<()> { win::move_new(from, to) }
#[cfg(windows)]
fn rename_over(from: &str, to: &str) -> std::io::Result<()> { win::replace(from, to) }

/// Gives `new` the access list and other attributes of `old`. `false` if that
/// is impossible, or if `old` has several names that would come apart.
#[cfg(unix)]
fn copy_metadata(old: &str, new: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    if std::fs::metadata(old)?.nlink() > 1 { return Ok(false); }
    let (o, n) = (std::ffi::CString::new(old)?, std::ffi::CString::new(new)?);
    #[cfg(target_os = "macos")]
    // SAFETY: both paths end with a zero, and no state is passed.
    return Ok(unsafe { libc::copyfile(o.as_ptr(), n.as_ptr(), std::ptr::null_mut(), libc::COPYFILE_ACL | libc::COPYFILE_XATTR) } == 0);
    #[cfg(target_os = "linux")]
    {
        // SAFETY: the paths and names end with a zero, and lengths are those of the buffers.
        let list = |p: &std::ffi::CString| fetch(|b, n| unsafe { libc::listxattr(p.as_ptr(), b.cast(), n) });
        let get = |p: &std::ffi::CString, k: &std::ffi::CString| fetch(|b, n| unsafe { libc::getxattr(p.as_ptr(), k.as_ptr(), b.cast(), n) });
        let names = match list(&o) { Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => return Ok(true), r => r? };
        for k in names.split(|b| *b == 0).filter(|k| !k.is_empty()) {
            let k = std::ffi::CString::new(k)?;
            let v = get(&o, &k)?;
            if get(&n, &k).is_ok_and(|x| x == v) { continue; }
            // SAFETY: as above.
            if unsafe { libc::setxattr(n.as_ptr(), k.as_ptr(), v.as_ptr().cast(), v.len(), 0) } != 0 { return Ok(false); }
        }
        // An access list that only the new file has comes from its folder.
        Ok(!list(&n)?.split(|b| *b == 0).any(|k| k == b"system.posix_acl_access" && !names.split(|b| *b == 0).any(|x| x == k)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    { let _ = (o, n); Ok(true) }
}
/// Replacing a file keeps them by itself.
#[cfg(windows)]
fn copy_metadata(_: &str, _: &str) -> std::io::Result<bool> { Ok(true) }

/// Calls something that fills a buffer or, without one, tells its size.
#[cfg(target_os = "linux")]
fn fetch(f: impl Fn(*mut u8, usize) -> isize) -> std::io::Result<Vec<u8>> {
    let n = f(std::ptr::null_mut(), 0);
    if n < 0 { return Err(std::io::Error::last_os_error()); }
    let mut v = vec![0u8; n as usize];
    let n = if v.is_empty() { 0 } else { f(v.as_mut_ptr(), v.len()) };
    if n < 0 { return Err(std::io::Error::last_os_error()); }
    v.truncate(n as usize);
    Ok(v)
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
                #[cfg(windows)]
                if symlink && calls_out(&e.path()) {
                    out.push(Entry { name: e.file_name().to_string_lossy().into_owned(), kind: Kind::Other, symlink, size: 0 });
                    continue;
                }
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
        #[cfg(windows)]
        if calls_out_below(root, path) { return Err(FsError::PermissionDenied); }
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
        let (from, to) = (from.to_owned(), to.to_owned());
        Ok(tokio::task::spawn_blocking(move || rename_new(&from, &to)).await.map_err(FsError::other)??)
    }

    async fn replace(&self, from: &str, to: &str) -> FsResult<bool> {
        let (from, to) = (from.to_owned(), to.to_owned());
        match tokio::task::spawn_blocking(move || rename_over(&from, &to)).await.map_err(FsError::other)? {
            // Files that are mounted by themselves, as in containers.
            Err(e) if e.kind() == std::io::ErrorKind::ResourceBusy => Ok(false),
            r => Ok(r.map(|()| true)?),
        }
    }

    async fn settle(&self, path: &str) -> FsResult<()> {
        // Windows only does this for files opened for writing, which a
        // read-only one cannot be. What was written has been flushed already.
        let f = tokio::fs::OpenOptions::new().read(true).write(cfg!(windows)).open(path).await;
        if cfg!(windows) && f.is_err() { return Ok(()); }
        Ok(f?.sync_all().await?)
    }

    async fn keep_metadata(&self, old: &str, new: &str) -> FsResult<bool> {
        let (old, new) = (old.to_owned(), new.to_owned());
        Ok(tokio::task::spawn_blocking(move || copy_metadata(&old, &new)).await.map_err(FsError::other)??)
    }

    async fn remove_dir(&self, path: &str) -> FsResult<()> {
        Ok(tokio::fs::remove_dir(path).await?)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nothing_is_replaced_by_renaming() {
        let d = tempfile::tempdir().unwrap();
        let at = |n: &str| crate::path::from_native(&d.path().join(n));
        let read = |n: &str| std::fs::read_to_string(d.path().join(n)).unwrap();
        let m = LocalMachine::default();
        for n in ["a", "b"] { std::fs::write(d.path().join(n), n).unwrap(); }
        std::fs::create_dir(d.path().join("dir")).unwrap();
        assert_eq!(m.rename(&at("a"), &at("b")).await, Err(FsError::Exists));
        assert_eq!(m.rename(&at("dir"), &at("b")).await, Err(FsError::Exists));
        assert!(m.rename(&at("a"), &at("dir")).await.is_err());
        assert_eq!((read("a"), read("b")), ("a".into(), "b".into()));
        m.rename(&at("a"), &at("c")).await.unwrap();
        // The same name in other letters is no other file.
        m.rename(&at("c"), &at("C")).await.unwrap();
        assert!(m.list(&at("")).await.unwrap().iter().any(|e| e.name == "C"));
        m.rename(&at("dir"), &at("DIR")).await.unwrap();
        assert_eq!(read("C"), "a");
        assert_eq!(m.rename(&at("none"), &at("x")).await, Err(FsError::NotFound));

        // Many at once: one wins, and nobody's file is lost.
        for i in 0..32 { std::fs::write(d.path().join(format!("r{i}")), i.to_string()).unwrap(); }
        let done = futures::future::join_all((0..32).map(|i| { let (f, t) = (at(&format!("r{i}")), at("one")); async move { LocalMachine::default().rename(&f, &t).await.is_ok() } })).await;
        assert_eq!(done.iter().filter(|d| **d).count(), 1);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with('r')).count(), 31);
    }

    #[cfg(unix)]
    #[test]
    fn links_into_the_network_are_recognised() {
        let d = tempfile::tempdir().unwrap();
        let link = |to: &str, n: &str| std::os::unix::fs::symlink(to, d.path().join(n)).unwrap();
        std::fs::create_dir(d.path().join("dir")).unwrap();
        for (to, n) in [("//host/x", "away"), ("away", "twice"), ("dir", "near"), ("round", "round"), ("none", "gone")] { link(to, n); }
        let out = |n: &str| calls_out(&d.path().join(n));
        assert!(out("away") && out("twice") && out("round"));
        assert!(!out("near") && !out("dir") && !out("gone") && !out("missing"));
        let root = d.path().to_str().unwrap();
        assert!(calls_out_below(root, &format!("{root}/away/a.png")) && !calls_out_below(root, &format!("{root}/near/a.png")));
    }

    #[cfg(unix)]
    #[test]
    fn renaming_without_help_of_the_system() {
        let d = tempfile::tempdir().unwrap();
        let at = |n: &str| d.path().join(n).to_str().unwrap().to_owned();
        for n in ["a", "b"] { std::fs::write(at(n), n).unwrap(); }
        assert_eq!(rename_linked(&at("a"), &at("b")).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        rename_linked(&at("a"), &at("c")).unwrap();
        assert!(std::fs::metadata(at("a")).is_err() && std::fs::read(at("c")).unwrap() == b"a" && std::fs::read(at("b")).unwrap() == b"b");
        // Two names of one file are two files here.
        std::fs::hard_link(at("b"), at("B")).unwrap_or(());
        if std::fs::read_dir(d.path()).unwrap().count() == 3 { assert!(!only_case(&at("b"), &at("B"))); assert!(rename_new(&at("b"), &at("B")).is_err()); }
    }
}
