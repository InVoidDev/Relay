//! SSH as a machine backend: connections, SFTP and remote commands.

mod connect;
pub mod known_hosts;
mod machine;
mod supervisor;

pub use connect::{Conn, Credentials};
pub use machine::SshMachine;
pub use supervisor::{RouteSource, supervise};

use crate::vault::Secret;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Auth {
    /// Not chosen yet: the SSH agent, then default key files, then a password
    /// prompt. Replaced by whichever of them worked on the first connection.
    #[default]
    Default,
    /// Ask for the password when connecting.
    AskPassword,
    /// Use the password saved in the vault for this host.
    SavedPassword,
    KeyFile { path: String },
    /// An identity from the vault.
    Identity { id: String },
    Agent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostProfile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub user: String,
    pub port: u16,
    pub auth: Auth,
    pub auto_reconnect: bool,
    pub connect_at_startup: bool,
    /// Profiles to tunnel through, outermost first.
    pub jump: Vec<String>,
    pub read_only: bool,
    /// Keep terminals alive on the server with tmux.
    pub tmux: bool,
    /// Keep no text of its files on this computer: neither earlier versions
    /// nor recovery files.
    pub no_copies: bool,
}

impl Default for HostProfile {
    fn default() -> Self {
        Self {
            id: crate::vault::new_id(), name: String::new(), host: String::new(), user: String::new(), port: 22,
            auth: Auth::Default, auto_reconnect: true, connect_at_startup: false, jump: Vec::new(),
            read_only: false, tmux: false, no_copies: false,
        }
    }
}

impl HostProfile {
    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.host } else { &self.name }
    }
    /// Where secrets for this server go. A saved password belongs to it.
    pub fn endpoint(&self) -> String { format!("{}@{}:{}", self.effective_user(), self.host.trim().to_lowercase(), self.port) }
    pub fn effective_user(&self) -> String {
        if self.user.is_empty() {
            std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_else(|_| "root".into())
        } else {
            self.user.clone()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnState {
    Offline { error: Option<String> },
    Connecting,
    Online,
    /// The connection dropped; another attempt follows in `wait` seconds.
    Retrying { error: String, wait: u64 },
}

impl ConnState {
    pub fn online(&self) -> bool {
        matches!(self, ConnState::Online)
    }
}

/// Something only the user can answer.
#[derive(Clone, Debug)]
pub enum Question {
    /// Accept with an empty answer list.
    HostKey {
        host: String,
        algorithm: String,
        fingerprint: String,
        /// Too short to withstand an effort to forge it.
        weak: bool,
    },
    /// Each prompt is a label and whether the answer may be shown.
    Secrets { title: String, detail: String, prompts: Vec<(String, bool)> },
    /// The same, but asked by the server in its own words.
    Server { user: String, says: String, prompts: Vec<(String, bool)> },
}

/// Text of a server's choice, made fit to be shown: without characters that
/// control or reorder, and not longer than `most`.
fn plain(s: &str, most: usize) -> String {
    let hidden = |c: char| (c.is_control() && c != '\n') || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    let s: String = s.replace("\r\n", "\n").chars().filter(|c| !hidden(*c)).collect();
    let s = s.trim();
    if s.chars().count() > most { s.chars().take(most).chain(['…']).collect() } else { s.into() }
}
/// The same on one line.
fn quoted(s: &str, most: usize) -> String { plain(&s.split_whitespace().collect::<Vec<_>>().join(" "), most) }

#[async_trait]
pub trait Prompter: Send + Sync {
    /// `None` when the user cancels.
    async fn ask(&self, host_id: &str, q: Question) -> Option<Vec<Secret>>;
}

/// Where host keys are looked up. New ones are only ever added to `own`.
#[derive(Clone, Debug)]
pub struct KnownHosts {
    pub own: PathBuf,
    pub system: Vec<PathBuf>,
}

impl KnownHosts {
    pub fn new(own: PathBuf) -> Self {
        let mut system = Vec::new();
        if let Some(h) = dirs::home_dir() {
            system.push(h.join(".ssh/known_hosts"));
        }
        if cfg!(unix) {
            system.push("/etc/ssh/ssh_known_hosts".into());
        }
        Self { own, system }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum SshError {
    #[error("cannot reach {0}: {1}")]
    Unreachable(String, String),
    #[error("timed out")]
    Timeout,
    #[error(
        "THE HOST KEY OF {host} HAS CHANGED. Someone may be intercepting this connection, or the server was \
         reinstalled. Expected key: {location}. If the change is legitimate, remove that entry and reconnect. \
         Presented key: {fingerprint}"
    )]
    HostKeyChanged { host: String, location: String, fingerprint: String },
    #[error("{0} and Relay have no secure method in common ({1}). The server's SSH software may be very old")]
    NoCommon(String, String),
    #[error("the server cannot be checked, as the list of known servers {0}. Repair it and connect again")]
    KnownHosts(String),
    #[error("the host key of {0} has been revoked")]
    HostKeyRevoked(String),
    #[error("host key verification was declined")]
    HostKeyRejected,
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Protocol(String),
}

impl SshError {
    /// Retrying cannot help until the user changes something.
    pub fn is_permanent(&self) -> bool {
        !matches!(self, SshError::Unreachable(..) | SshError::Timeout | SshError::Protocol(_))
    }
}

impl From<russh::Error> for SshError {
    fn from(e: russh::Error) -> Self {
        SshError::Protocol(quoted(&e.to_string(), 300))
    }
}
