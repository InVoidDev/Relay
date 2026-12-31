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
    async fn list(&self, path: &str) -> FsResult<Vec<Entry>>;
    async fn read(&self, path: &str) -> FsResult<Vec<u8>>;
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
    /// Removes a directory and its contents without following symlinks.
    async fn remove_tree(&self, path: &str) -> FsResult<()>;

    async fn open_read(&self, path: &str) -> FsResult<Reader>;
    /// Opens a new file for streaming; fails if it already exists.
    async fn open_write_new(&self, path: &str, mode: Option<u32>) -> FsResult<Writer>;

    /// Runs a POSIX shell script and captures its output.
    async fn exec(&self, script: &str) -> FsResult<ExecOutput>;
    /// Runs a script, streaming merged output until exit or until `cancel` turns true.
    async fn spawn(
        &self,
        script: &str,
        out: mpsc::Sender<ProcEvent>,
        cancel: watch::Receiver<bool>,
    ) -> FsResult<()>;
}
