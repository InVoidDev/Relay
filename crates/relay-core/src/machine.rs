//! The abstraction that makes local and remote machines interchangeable.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::fmt;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};

/// Identifies a machine: `local`, or the id of an SSH host profile.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MachineId(pub String);

impl MachineId {
    pub const LOCAL: &'static str = "local";
    pub fn local() -> Self {
        Self(Self::LOCAL.into())
    }
    pub fn is_local(&self) -> bool {
        self.0 == Self::LOCAL
    }
    /// Whether file names and commands follow the rules of Windows. Servers
    /// are taken for Unix-like systems.
    pub fn is_windows(&self) -> bool {
        cfg!(windows) && self.is_local()
    }
}

impl Default for MachineId {
    fn default() -> Self {
        Self::local()
    }
}

impl fmt::Display for MachineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A path that never loses track of the machine it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Location {
    pub machine: MachineId,
    pub path: String,
}

impl Location {
    pub fn new(machine: MachineId, path: impl Into<String>) -> Self {
        Self { machine, path: path.into() }
    }
    pub fn local(path: impl Into<String>) -> Self {
        Self::new(MachineId::local(), path)
    }
    pub fn name(&self) -> &str {
        crate::path::name(&self.path)
    }
    pub fn parent(&self) -> Option<Location> {
        crate::path::parent(&self.path).map(|p| Location::new(self.machine.clone(), p))
    }
    pub fn join(&self, name: &str) -> Location {
        Location::new(self.machine.clone(), crate::path::join(&self.path, name))
    }
    pub fn is_within(&self, root: &Location) -> bool {
        self.machine == root.machine && crate::path::is_within(&self.path, &root.path)
    }
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum FsError {
    #[error("not found")]
    NotFound,
    #[error("permission denied")]
    PermissionDenied,
    #[error("already exists")]
    Exists,
    #[error("not connected")]
    Disconnected,
    #[error("this machine or folder is marked read-only in Relay")]
    ReadOnly,
    #[error("file is too large ({} MB). The limit can be changed under Settings, Files", .0 >> 20)]
    TooLarge(u64),
    /// Links that lead out of a folder to be copied, or to other folders.
    #[error("it contains links to places outside of it: {}", .0.join(", "))]
    Links(Vec<String>),
    #[error("{0}")]
    Other(String),
}

pub type FsResult<T> = Result<T, FsError>;

impl FsError {
    pub fn other(e: impl fmt::Display) -> Self {
        Self::Other(e.to_string())
    }
}

impl From<std::io::Error> for FsError {
    fn from(e: std::io::Error) -> Self {
        use std::io::ErrorKind::*;
        match e.kind() {
            NotFound => Self::NotFound,
            PermissionDenied | ReadOnlyFilesystem => Self::PermissionDenied,
            AlreadyExists => Self::Exists,
            _ => Self::Other(e.to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub kind: Kind,
    pub size: u64,
    /// Seconds since the epoch. SFTP v3 has no finer resolution.
    pub mtime: u64,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
    pub symlink: bool,
    pub size: u64,
}

/// Directories first, then case-insensitive by name, as in Sublime Text.
pub fn sort_entries(v: &mut [Entry]) {
    v.sort_by_cached_key(|e| (e.kind != Kind::Dir, e.name.to_lowercase(), e.name.clone()));
}

#[derive(Clone, Debug, Default)]
pub struct ExecOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ExecOutput {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn err_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

/// Something to run on a machine.
///
/// A program gets its arguments as they are: they never become part of a text
/// that a shell reads, where a file name could turn into a command. Scripts
/// are for text the user or Relay wrote; what varies goes into `env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub what: What,
    pub dir: Option<String>,
    pub env: Vec<(String, String)>,
    /// Shell text that prepares the environment; not used on Windows.
    pub before: String,
    /// The most output `exec` accepts, in bytes.
    pub limit: usize,
    /// How long `exec` waits for the end.
    pub time: std::time::Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What { Program(String, Vec<String>), Script(String) }

impl Job {
    fn new(what: What) -> Self {
        Self { what, dir: None, env: Vec::new(), before: String::new(), limit: 16 << 20, time: std::time::Duration::from_secs(120) }
    }
    pub fn program<S: Into<String>>(name: &str, args: impl IntoIterator<Item = S>) -> Self {
        Self::new(What::Program(name.into(), args.into_iter().map(Into::into).collect()))
    }
    /// For `sh`, or for `cmd` on Windows.
    pub fn script(s: impl Into<String>) -> Self { Self::new(What::Script(s.into())) }
    pub fn dir(mut self, d: impl Into<String>) -> Self { self.dir = Some(d.into()); self }
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self { self.env.push((k.into(), v.into())); self }
    pub fn before(mut self, s: impl Into<String>) -> Self { self.before = s.into(); self }
    pub fn limit(mut self, n: usize) -> Self { self.limit = n; self }
    pub fn time(mut self, d: std::time::Duration) -> Self { self.time = d; self }
    /// All of it as text for a POSIX shell.
    pub fn to_sh(&self) -> String {
        use crate::path::sh_quote;
        let mut s = self.before.clone();
        if let Some(d) = &self.dir { s.push_str(&format!("cd {} || exit 127; ", sh_quote(d))); }
        for (k, v) in &self.env {
            debug_assert!(k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
            s.push_str(&format!("export {k}={}; ", sh_quote(v)));
        }
        match &self.what {
            What::Script(t) => s.push_str(t),
            What::Program(p, args) => {
                s.push_str("exec ");
                s.push_str(&sh_quote(p));
                for a in args { s.push(' '); s.push_str(&sh_quote(a)); }
            }
        }
        s
    }
}

#[derive(Debug)]
pub enum ProcEvent {
    Output(Vec<u8>),
    Exit(Option<i32>),
}

/// Resolves on a cancellation request. A dropped sender is not a request.
pub async fn cancelled_by(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|c| *c).await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub type Reader = Box<dyn AsyncRead + Send + Unpin>;
pub type Writer = Box<dyn AsyncWrite + Send + Unpin>;

/// A filesystem plus the ability to run commands on it.
///
/// Implementations must never block the caller's thread and must return
/// [`FsError::Disconnected`] promptly when the machine is unreachable.
#[async_trait]
pub trait Machine: Send + Sync {
    fn id(&self) -> &MachineId;

    /// Follows symlinks.
    async fn stat(&self, path: &str) -> FsResult<Stat>;
    /// Every name is a single component of a path.
    async fn list(&self, path: &str) -> FsResult<Vec<Entry>>;
    /// Fails with `TooLarge` for more than `limit` bytes, whatever size the
    /// machine claims the file has.
    async fn read(&self, path: &str, limit: u64) -> FsResult<Vec<u8>>;
    /// Reads a regular file and tells where it really is, but only if that is
    /// inside `root` once all links are followed.
    async fn read_below(&self, root: &str, path: &str, limit: u64) -> FsResult<(String, Vec<u8>)> {
        let (root, at) = (self.canonicalize(root).await?, self.canonicalize(path).await?);
        if !crate::path::is_within(&at, &root) || self.stat(&at).await?.kind != Kind::File { return Err(FsError::PermissionDenied); }
        let data = self.read(&at, limit).await?;
        // A link may have been put into the way meanwhile.
        if self.canonicalize(&at).await? != at { return Err(FsError::PermissionDenied); }
        Ok((at, data))
    }
    async fn canonicalize(&self, path: &str) -> FsResult<String>;
    async fn home(&self) -> FsResult<String>;

    /// Creates a file, failing if anything already exists at `path`.
    async fn create_new(&self, path: &str, data: &[u8], mode: Option<u32>) -> FsResult<()>;
    /// Truncates and rewrites an existing file, keeping its inode.
    async fn write_in_place(&self, path: &str, data: &[u8]) -> FsResult<()>;
    /// Renames, failing if the destination exists.
    async fn rename(&self, from: &str, to: &str) -> FsResult<()>;
    /// Atomically replaces `to` with `from`.
    /// `Ok(false)` means the machine cannot do this atomically.
    async fn replace(&self, from: &str, to: &str) -> FsResult<bool>;
    async fn mkdir(&self, path: &str) -> FsResult<()>;
    async fn remove_file(&self, path: &str) -> FsResult<()>;
    /// Removes a directory that is empty, and fails for any other.
    async fn remove_dir(&self, path: &str) -> FsResult<()>;
    /// Removes a directory and its contents without following symlinks.
    async fn remove_tree(&self, path: &str) -> FsResult<()>;

    /// Makes what was written to a file outlast a failure of the machine, as
    /// far as it can. Called before the only other copy is deleted.
    async fn settle(&self, _path: &str) -> FsResult<()> { Ok(()) }
    /// Gives `new`, which is about to replace `old`, what a file has besides its
    /// content, owner and mode, such as access lists. `Ok(false)` means that
    /// replacing the file would lose something.
    async fn keep_metadata(&self, _old: &str, _new: &str) -> FsResult<bool> { Ok(true) }

    async fn open_read(&self, path: &str) -> FsResult<Reader>;
    /// Opens a new file for streaming; fails if it already exists.
    async fn open_write_new(&self, path: &str, mode: Option<u32>) -> FsResult<Writer>;

    /// Runs something and captures its output, within the job's limits.
    async fn exec(&self, job: &Job) -> FsResult<ExecOutput>;
    /// Runs something, streaming merged output until exit or until `cancel` turns true.
    async fn spawn(
        &self,
        job: &Job,
        out: mpsc::Sender<ProcEvent>,
        cancel: watch::Receiver<bool>,
    ) -> FsResult<()>;
}
