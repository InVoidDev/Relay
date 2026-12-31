//! Establishing and authenticating SSH connections.

use super::known_hosts::{self, Verdict};
use super::*;
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse as Kbi};
use russh::keys::agent::{AgentIdentity, client::AgentClient};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{MethodKind, MethodSet};
use russh_sftp::client::SftpSession;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;

/// Secrets resolved from the vault before connecting.
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    pub username: Option<String>,
    pub password: Option<Secret>,
    pub key: Option<(Secret, Option<Secret>)>,
}

const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct Client {
    host: String,
    port: u16,
    id: String,
    known: KnownHosts,
    prompter: Arc<dyn Prompter>,
    prompting: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<SshError>>>,
    /// Dropped together with the session, which signals disconnection.
    _alive: watch::Sender<()>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        let fail = |e| {
            *self.failure.lock().unwrap() = Some(e);
            Ok(false)
        };
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return fail(SshError::Protocol("host certificates are not supported".into()));
        };
        let fingerprint = known_hosts::fingerprint(key);
        match known_hosts::verify(&self.known, &self.host, self.port, key) {
            Err(e) => fail(e),
            Ok(Verdict::Trusted) => Ok(true),
            Ok(Verdict::Revoked) => fail(SshError::HostKeyRevoked(self.host.clone())),
            Ok(Verdict::Changed { location }) => {
                fail(SshError::HostKeyChanged { host: self.host.clone(), location, fingerprint })
            }
            Ok(Verdict::Unknown) => {
                self.prompting.store(true, Ordering::Relaxed);
                let q = Question::HostKey {
                    host: if self.port == 22 { self.host.clone() } else { format!("{}:{}", self.host, self.port) },
                    algorithm: key.algorithm().to_string(),
                    fingerprint,
                    weak: known_hosts::is_weak(key),
                };
                let answer = self.prompter.ask(&self.id, q).await;
                self.prompting.store(false, Ordering::Relaxed);
                if answer.is_none() {
                    return fail(SshError::HostKeyRejected);
                }
                if let Err(e) = known_hosts::learn(&self.known.own, &self.host, self.port, key) {
                    log::warn!("cannot record host key: {e}");
                }
                Ok(true)
            }
        }
    }
}

/// A live connection. Dropping it closes the session.
pub struct Conn {
    pub(super) handle: Handle<Client>,
    pub(super) sftp: SftpSession,
    pub(super) home: String,
    /// Bytes received over SFTP, less those of files that were read.
    pub(super) seen: Arc<AtomicU64>,
    closed: watch::Receiver<()>,
    dead: watch::Sender<bool>,
    _jumps: Vec<Handle<Client>>,
    /// How profiles without a chosen method were signed in to.
    pub(super) learned: Vec<(String, Auth)>,
}

impl Conn {
    /// Resolves once the connection is unusable.
    pub async fn wait_closed(&self) {
        let (mut c, mut d) = (self.closed.clone(), self.dead.subscribe());
        tokio::select! {
            _ = async { while c.changed().await.is_ok() {} } => {}
            _ = async { let _ = d.wait_for(|d| *d).await; } => {}
        }
    }
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed() || *self.dead.borrow() || self.closed.has_changed().is_err()
    }
    /// Gives up on a connection that stopped responding.
    pub fn abandon(&self) {
        let _ = self.dead.send_replace(true);
    }
    pub async fn close(&self) {
        let bye = self.handle.disconnect(russh::Disconnect::ByApplication, "", "en");
        let _ = tokio::time::timeout(Duration::from_secs(1), bye).await;
        self.abandon();
    }
}

/// Connects to the last profile of `route`, tunnelling through the others.
pub async fn connect(
    route: &[(HostProfile, Credentials)],
    known: &KnownHosts,
    prompter: &Arc<dyn Prompter>,
) -> Result<Conn, SshError> {
    let mut jumps: Vec<Handle<Client>> = Vec::new();
    let mut last = None;
    let mut learned = Vec::new();
    for (i, (p, creds)) in route.iter().enumerate() {
        let (alive, closed) = watch::channel(());
        let prompting = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let client = Client {
            host: p.host.clone(), port: p.port, id: p.id.clone(), known: known.clone(), prompter: prompter.clone(),
            prompting: prompting.clone(), failure: failure.clone(), _alive: alive,
        };
        let mut preferred = russh::Preferred::default();
        // Without SHA-1, like OpenSSH since 8.8: such a signature could be forged.
        preferred.key.to_mut().retain(|k| !matches!(k, russh::keys::Algorithm::Rsa { hash: None }));
        let recorded = known_hosts::known_algorithms(known, &p.host, p.port)?;
        if !recorded.is_empty() {
            let mut keys = preferred.key.to_vec();
            keys.sort_by_key(|k| !recorded.iter().any(|r| same_type(r, k)));
            preferred.key = Cow::Owned(keys);
        }
        let mut config = client::Config::default();
        config.preferred = preferred;
        config.nodelay = true;
        config.keepalive_interval = Some(Duration::from_secs(5));
        config.keepalive_max = 3;
        config.window_size = 8 * 1024 * 1024;
        let config = Arc::new(config);
        let target = format!("{}:{}", p.host, p.port);
        let result = if let Some(j) = jumps.last() {
            let ch = tokio::time::timeout(TCP_TIMEOUT, j.channel_open_direct_tcpip(p.host.clone(), p.port as u32, "127.0.0.1", 0))
                .await
                .map_err(|_| SshError::Timeout)?
                .map_err(|e| SshError::Unreachable(target.clone(), e.to_string()))?;
            handshake(client::connect_stream(config, ch.into_stream(), client), &prompting).await
        } else {
            let tcp = tokio::time::timeout(TCP_TIMEOUT, tokio::net::TcpStream::connect((p.host.as_str(), p.port)))
                .await
                .map_err(|_| SshError::Unreachable(target.clone(), "timed out".into()))?
                .map_err(|e| SshError::Unreachable(target.clone(), e.to_string()))?;
            let _ = tcp.set_nodelay(true);
            handshake(client::connect_stream(config, tcp, client), &prompting).await
        };
        let mut handle = match result {
            Ok(h) => h,
            // The handler knows precisely why it refused the server.
            Err(e) => return Err(failure.lock().unwrap().take().unwrap_or(match e {
                SshError::Protocol(m) if m.contains("No common") => SshError::NoCommon(target, m),
                e => e,
            })),
        };
        let how = authenticate(&mut handle, p, creds, prompter).await?;
        if let (Auth::Default, Some(how)) = (&p.auth, how) { learned.push((p.id.clone(), how)); }
        if i + 1 < route.len() {
            jumps.push(handle);
        } else {
            last = Some((handle, closed));
        }
    }
    let (handle, closed) = last.ok_or_else(|| SshError::Protocol("no route".into()))?;
    let open = async {
        let ch = handle.channel_open_session().await?;
        ch.request_subsystem(true, "sftp").await?;
        let seen = Arc::<AtomicU64>::default();
        let sftp = SftpSession::new(super::machine::Metered { inner: ch.into_stream(), seen: seen.clone() })
            .await
            .map_err(|e| SshError::Protocol(format!("the server does not offer SFTP ({e})")))?;
        sftp.set_timeout(15);
        let home = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".into());
        Ok::<_, SshError>((sftp, home, seen))
    };
    let (sftp, home, seen) = tokio::time::timeout(STEP_TIMEOUT, open).await.map_err(|_| SshError::Timeout)??;
    Ok(Conn { handle, sftp, home, seen, closed, dead: watch::channel(false).0, _jumps: jumps, learned })
}

fn same_type(a: &russh::keys::Algorithm, b: &russh::keys::Algorithm) -> bool {
    use russh::keys::Algorithm::*;
    matches!((a, b), (Rsa { .. }, Rsa { .. })) || a == b
}

/// Times out a stalled handshake, but not a user reading a fingerprint.
async fn handshake(
    f: impl Future<Output = Result<Handle<Client>, russh::Error>>,
    prompting: &AtomicBool,
) -> Result<Handle<Client>, SshError> {
    tokio::pin!(f);
    let mut idle = Duration::ZERO;
    let tick = Duration::from_millis(500);
    loop {
        tokio::select! {
            r = &mut f => return Ok(r?),
            _ = tokio::time::sleep(tick) => {
                idle = if prompting.load(Ordering::Relaxed) { Duration::ZERO } else { idle + tick };
                if idle > STEP_TIMEOUT { return Err(SshError::Timeout); }
            }
        }
    }
}

enum Step {
    Done,
    /// Rejected; the server still accepts these methods.
    Next { remaining: MethodSet, partial: bool },
}

impl From<AuthResult> for Step {
    fn from(r: AuthResult) -> Self {
        match r {
            AuthResult::Success => Step::Done,
            AuthResult::Failure { remaining_methods, partial_success } => {
                Step::Next { remaining: remaining_methods, partial: partial_success }
            }
        }
    }
}

struct Session<'a> {
    h: &'a mut Handle<Client>,
    user: String,
    p: &'a HostProfile,
    prompter: &'a Arc<dyn Prompter>,
}

/// Signs in and tells which method did it, or `None` if none was needed. With
/// several factors it is the first, as the others are asked for in any case.
async fn authenticate(
    h: &mut Handle<Client>,
    p: &HostProfile,
    c: &Credentials,
    prompter: &Arc<dyn Prompter>,
) -> Result<Option<Auth>, SshError> {
    let user = c.username.clone().filter(|u| !u.is_empty()).unwrap_or_else(|| p.effective_user());
    let mut s = Session { h, user, p, prompter };
    // Also reveals which methods the server supports.
    let mut remaining = match Step::from(s.h.authenticate_none(s.user.clone()).await?) {
        Step::Done => return Ok(None),
        Step::Next { remaining, .. } => remaining,
    };
    let mut first = None;
    // Without a choice, keys are only worth trying where they are accepted.
    let guess = p.auth == Auth::Default && remaining.contains(&MethodKind::PublicKey);
    let mut guess_keys = guess;
    let mut tried = Vec::new();
    let mut partial = false;

    let keys: Vec<(Secret, Option<Secret>, String)> = match &p.auth {
        Auth::Identity { .. } => c.key.iter().map(|(k, pass)| (k.clone(), pass.clone(), "vault key".into())).collect(),
        Auth::KeyFile { path } => vec![(read_key(path)?, None, path.clone())],
        _ => Vec::new(),
    };
    for (k, pass, label) in keys {
        match s.key(&k, pass, &label).await? {
            Step::Done => return Ok(Some(p.auth.clone())),
            Step::Next { remaining: r, partial: pa } => { remaining = r; partial |= pa; tried.push(label); }
        }
    }
    if p.auth == Auth::Agent || guess {
        match s.agent().await {
            Ok(Some(Step::Done)) => return Ok(Some(Auth::Agent)),
            Ok(Some(Step::Next { remaining: r, partial: pa })) => {
                remaining = r;
                tried.push("SSH agent".into());
                if pa { partial = true; first = Some(Auth::Agent); }
            }
            // Like `ssh`, fall back to the usual keys while the agent has none.
            Ok(None) => { guess_keys = true; tried.push("SSH agent (no keys)".into()); }
            Err(e) => { guess_keys = true; if p.auth == Auth::Agent { tried.push(format!("SSH agent ({e})")); } }
        }
    }
    if guess_keys && !partial {
        for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let Some(path) = dirs::home_dir().map(|h| h.join(".ssh").join(name)).filter(|f| f.is_file()) else { continue };
            let label = path.display().to_string();
            let Ok(k) = read_key(&label) else { continue };
            let this = Auth::KeyFile { path: format!("~/.ssh/{name}") };
            match s.key(&k, None, &label).await? {
                Step::Done => return Ok(Some(this)),
                Step::Next { remaining: r, partial: pa } => {
                    remaining = r;
                    tried.push(label);
                    if pa { partial = true; first = Some(this); }
                }
            }
            if partial { break; }
        }
    }
    let wants_password = partial || c.password.is_some()
        || matches!(p.auth, Auth::Default | Auth::AskPassword | Auth::SavedPassword);
    if wants_password {
        let mut saved = c.password.clone();
        for attempt in 0..3 {
            let r = if remaining.contains(&MethodKind::Password) && !partial {
                let pw = match saved.take() {
                    Some(p) => p,
                    None => s.ask_password(attempt > 0).await?,
                };
                Step::from(s.h.authenticate_password(s.user.clone(), pw.expose()).await?)
            } else if remaining.contains(&MethodKind::KeyboardInteractive) {
                s.interactive(saved.take()).await?
            } else {
                break;
            };
            match r {
                Step::Done => return Ok(first.or(Some(Auth::AskPassword))),
                Step::Next { remaining: r, partial: pa } => { remaining = r; partial |= pa; }
            }
            if attempt == 0 { tried.push("password".into()); }
        }
    }
    let list = |v: Vec<String>| if v.is_empty() { "nothing".into() } else { v.join(", ") };
    let offered = list(remaining.iter().map(|m| <&'static str>::from(m).to_owned()).collect());
    Err(SshError::Auth(format!("{} was refused for {}; tried {}; the server accepts {offered}", p.title(), s.user, list(tried))))
}

fn read_key(path: &str) -> Result<Secret, SshError> {
    let full = match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => path.into(),
    };
    std::fs::read_to_string(&full).map(Secret::new).map_err(|e| SshError::Auth(format!("cannot read the key {path}: {e}")))
}

impl Session<'_> {
    async fn key(&mut self, text: &Secret, mut pass: Option<Secret>, label: &str) -> Result<Step, SshError> {
        let mut attempt = 0;
        let key = loop {
            // Decrypting a key is deliberately slow; keep it off the reactor.
            let (t, p) = (text.clone(), pass.clone());
            match tokio::task::spawn_blocking(move || crate::vault::parse_key(&t, p.as_ref())).await.map_err(|e| SshError::Protocol(e.to_string()))? {
                Ok(k) => break k,
                Err(crate::vault::VaultError::WrongPassphrase) if attempt < 3 => {
                    attempt += 1;
                    let q = Question::Secrets {
                        title: format!("Passphrase for {label}"),
                        detail: if pass.is_some() { "That passphrase was not correct.".into() } else { String::new() },
                        prompts: vec![("Passphrase".into(), false)],
                    };
                    pass = Some(self.ask(q).await?.into_iter().next().unwrap_or_default());
                }
                Err(e) => return Err(SshError::Auth(format!("{label}: {e}"))),
            }
        };
        let hash = self.h.best_supported_rsa_hash().await?.flatten();
        Ok(self.h.authenticate_publickey(self.user.clone(), PrivateKeyWithHashAlg::new(Arc::new(key), hash)).await?.into())
    }

    async fn agent(&mut self) -> Result<Option<Step>, String> {
        let err = |e: russh::keys::Error| e.to_string();
        #[cfg(unix)]
        let mut agent = AgentClient::connect_env().await.map_err(err)?.dynamic();
        #[cfg(windows)]
        let mut agent = match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            Ok(a) => a.dynamic(),
            Err(_) => AgentClient::connect_pageant().await.map_err(err)?.dynamic(),
        };
        let hash = self.h.best_supported_rsa_hash().await.map_err(|e| e.to_string())?.flatten();
        let mut last = None;
        // Servers usually disconnect after six failures.
        for id in agent.request_identities().await.map_err(err)?.into_iter().take(5) {
            let AgentIdentity::PublicKey { key, .. } = id else { continue };
            let hash = if key.algorithm().is_rsa() { hash } else { None };
            let r = self.h.authenticate_publickey_with(self.user.clone(), key, hash, &mut agent).await.map_err(|e| format!("{e:?}"))?;
            match Step::from(r) {
                Step::Next { partial: false, remaining } => last = Some(Step::Next { partial: false, remaining }),
                other => return Ok(Some(other)),
            }
        }
        Ok(last)
    }

    async fn ask(&self, q: Question) -> Result<Vec<Secret>, SshError> {
        self.prompter.ask(&self.p.id, q).await.ok_or(SshError::Cancelled)
    }

    async fn ask_password(&self, retry: bool) -> Result<Secret, SshError> {
        let q = Question::Secrets {
            title: format!("Password for {}@{}", self.user, self.p.title()),
            detail: if retry { "That password was not accepted.".into() } else { String::new() },
            prompts: vec![("Password".into(), false)],
        };
        Ok(self.ask(q).await?.into_iter().next().unwrap_or_default())
    }

    async fn interactive(&mut self, mut saved: Option<Secret>) -> Result<Step, SshError> {
        let mut r = self.h.authenticate_keyboard_interactive_start(self.user.clone(), None).await?;
        let mut rounds = 0;
        loop {
            r = match r {
                Kbi::Success => return Ok(Step::Done),
                Kbi::Failure { remaining_methods, partial_success } => {
                    return Ok(Step::Next { remaining: remaining_methods, partial: partial_success });
                }
                Kbi::InfoRequest { name, instructions, prompts } => {
                    rounds += 1;
                    if rounds > 20 || prompts.len() > 10 { return Err(SshError::Auth("the server asks too many questions".into())); }
                    let answers = if prompts.is_empty() {
                        Vec::new()
                    } else if prompts.len() == 1 && !prompts[0].echo && saved.is_some() {
                        vec![saved.take().unwrap()]
                    } else {
                        // All of this is text of the server's choice. It must not pass for Relay's own.
                        let says = [name, instructions].iter().map(|s| plain(s, 600)).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
                        let prompts = prompts.into_iter().map(|p| (quoted(&p.prompt, 120), p.echo)).collect();
                        self.ask(Question::Server { user: self.user.clone(), says, prompts }).await?
                    };
                    self.h.authenticate_keyboard_interactive_respond(answers.iter().map(|a| a.expose().to_owned()).collect()).await?
                }
            };
        }
    }
}
