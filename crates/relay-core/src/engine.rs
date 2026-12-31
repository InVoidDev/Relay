//! Owns the runtime, the machines and their connections.

use crate::local::LocalMachine;
use crate::machine::*;
use crate::monitor::{CpuSample, Metrics};
use crate::persist::Dirs;
use crate::ssh::*;
use crate::vault::{Secret, Vault};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{mpsc, oneshot, watch};

pub enum Event {
    State(MachineId, ConnState),
    Metrics(MachineId, Metrics),
    /// Reply through the channel; dropping it cancels.
    Ask { host: String, question: Question, reply: oneshot::Sender<Option<Vec<Secret>>> },
}

pub type Notify = Arc<dyn Fn(Event) + Send + Sync>;

struct Link {
    machine: Arc<SshMachine>,
    want: watch::Sender<bool>,
}

pub struct Engine {
    pub rt: tokio::runtime::Runtime,
    pub dirs: Dirs,
    pub known: KnownHosts,
    pub vault: Arc<Mutex<Vault>>,
    local: Arc<LocalMachine>,
    hosts: Arc<RwLock<Vec<HostProfile>>>,
    /// Passwords typed for the next connection only.
    once: Arc<Mutex<HashMap<String, (String, Secret)>>>,
    links: Mutex<HashMap<String, Link>>,
    notify: Notify,
    /// Seconds between metric samples; 0 turns monitoring off.
    monitor: watch::Sender<u64>,
}

struct Ask(Notify);

#[async_trait]
impl Prompter for Ask {
    async fn ask(&self, host: &str, question: Question) -> Option<Vec<Secret>> {
        let (reply, rx) = oneshot::channel();
        (self.0)(Event::Ask { host: host.into(), question, reply });
        rx.await.ok().flatten()
    }
}

struct Routes {
    hosts: Arc<RwLock<Vec<HostProfile>>>,
    vault: Arc<Mutex<Vault>>,
    once: Arc<Mutex<HashMap<String, (String, Secret)>>>,
    file: std::path::PathBuf,
}

#[async_trait]
impl RouteSource for Routes {
    async fn route(&self, id: &str) -> Result<Vec<(HostProfile, Credentials)>, SshError> {
        let hosts = self.hosts.read().unwrap().clone();
        let mut order = Vec::new();
        expand(&hosts, id, &mut order, &mut Vec::new())?;
        let mut vault = self.vault.lock().unwrap();
        order.into_iter().map(|p| {
            let mut c = Credentials::default();
            let locked = || SshError::Auth("the vault is locked; unlock it and connect again".into());
            match &p.auth {
                Auth::SavedPassword => {
                    if !vault.unlocked() { return Err(locked()); }
                    let to = p.endpoint();
                    c.password = vault.password(&p.id, &to).cloned();
                    if c.password.is_some() { vault.bind_password(&p.id, &to).map_err(|e| SshError::Auth(e.to_string()))?; }
                }
                Auth::Identity { id } => {
                    if !vault.unlocked() { return Err(locked()); }
                    let i = vault.identity(id).ok_or_else(|| SshError::Auth(format!("{} uses an identity that no longer exists", p.title())))?;
                    c.username = Some(i.username.clone()).filter(|u| !u.is_empty());
                    c.password = i.password.clone();
                    c.key = i.private_key.clone().map(|k| (k, i.passphrase.clone()));
                }
                Auth::AskPassword => c.password = self.once.lock().unwrap().remove(&p.id).filter(|o| o.0 == p.endpoint()).map(|o| o.1),
                _ => {}
            }
            Ok((p, c))
        }).collect()
    }
    fn learned(&self, id: &str, auth: Auth) {
        let r = change(&self.hosts, &self.file, |hosts| {
            // The user may have chosen in the meantime.
            if let Some(h) = hosts.iter_mut().find(|h| h.id == id && h.auth == Auth::Default) { h.auth = auth; }
        });
        if let Err(e) = r { log::warn!("cannot save the servers: {e}"); }
    }
}

/// Changes the list of servers, in memory only once that is on the disk.
fn change(hosts: &RwLock<Vec<HostProfile>>, file: &std::path::Path, f: impl FnOnce(&mut Vec<HostProfile>)) -> std::io::Result<()> {
    let mut h = hosts.write().unwrap();
    let mut new = h.clone();
    f(&mut new);
    if new != *h { crate::persist::save_json(file, &new)?; }
    *h = new;
    Ok(())
}

/// Jump hosts, each preceded by its own, followed by the host itself.
fn expand(hosts: &[HostProfile], id: &str, out: &mut Vec<HostProfile>, path: &mut Vec<String>) -> Result<(), SshError> {
    if path.iter().any(|p| p == id) { return Err(SshError::Protocol("the jump host configuration loops".into())); }
    let p = hosts.iter().find(|h| h.id == id).ok_or_else(|| SshError::Auth("a jump host is not configured".into()))?;
    path.push(id.into());
    for j in &p.jump {
        if !out.iter().any(|o| o.id == *j) { expand(hosts, j, out, path)?; }
    }
    path.pop();
    out.push(p.clone());
    Ok(())
}

impl Engine {
    pub fn new(dirs: Dirs, notify: Notify) -> std::io::Result<Arc<Self>> {
        dirs.create()?;
        let (hosts, warning) = crate::persist::load_json::<Vec<HostProfile>>(&dirs.config.join("hosts.json"));
        if let Some(w) = warning { log::warn!("{w}"); }
        Ok(Arc::new(Self {
            rt: tokio::runtime::Builder::new_multi_thread().worker_threads(3).enable_all().thread_name("relay-io").build()?,
            known: KnownHosts::new(dirs.config.join("known_hosts")),
            vault: Arc::new(Mutex::new(Vault::at(&dirs.config))),
            dirs, local: Arc::default(), hosts: Arc::new(RwLock::new(hosts)), once: Arc::default(), links: Mutex::default(), notify,
            monitor: watch::channel(5).0,
        }))
    }

    // ---- hosts ----------------------------------------------------------

    pub fn hosts(&self) -> Vec<HostProfile> { self.hosts.read().unwrap().clone() }
    pub fn host(&self, id: &str) -> Option<HostProfile> { self.hosts.read().unwrap().iter().find(|h| h.id == id).cloned() }
    /// Adds or changes a server. One that is now another computer or account
    /// is disconnected, and gets nothing that was meant for the old one.
    pub fn put_host(&self, p: HostProfile) -> std::io::Result<()> {
        let old = self.host(&p.id).filter(|o| o.endpoint() != p.endpoint());
        if let Some(o) = &old && o.auth == Auth::SavedPassword {
            // A password of an earlier version does not know its place yet.
            let mut v = self.vault.lock().unwrap();
            if v.unlocked() { v.bind_password(&o.id, &o.endpoint()).map_err(std::io::Error::other)?; }
            else if v.exists() { return Err(std::io::Error::other("the vault must be unlocked to change a server with a saved password")); }
        }
        let id = MachineId(p.id.clone());
        change(&self.hosts, &self.dirs.config.join("hosts.json"), |h| match h.iter_mut().find(|x| x.id == p.id) { Some(x) => *x = p, None => h.push(p) })?;
        if old.is_some() {
            self.once.lock().unwrap().remove(&id.0);
            if self.links.lock().unwrap().contains_key(&id.0) { self.disconnect(&id); }
        }
        Ok(())
    }
    pub fn remove_host(&self, id: &str) -> std::io::Result<()> {
        change(&self.hosts, &self.dirs.config.join("hosts.json"), |h| { h.retain(|x| x.id != id); h.iter_mut().for_each(|x| x.jump.retain(|j| j != id)); })?;
        self.links.lock().unwrap().remove(id);
        self.once.lock().unwrap().remove(id);
        Ok(())
    }
    /// Uses this password for the next connection and then forgets it.
    pub fn password_once(&self, id: &str, p: Option<Secret>) {
        let to = self.host(id).map(|h| h.endpoint());
        let mut o = self.once.lock().unwrap();
        match p.zip(to) { Some((p, to)) => drop(o.insert(id.into(), (to, p))), None => drop(o.remove(id)) }
    }
    /// The user-visible name of a machine.
    pub fn title(&self, m: &MachineId) -> String {
        if m.is_local() { "Local".into() } else { self.host(&m.0).map_or_else(|| m.0.clone(), |h| h.title().to_owned()) }
    }
    pub fn set_monitoring(&self, seconds: u64) { self.monitor.send_replace(seconds); }

    // ---- machines -------------------------------------------------------

    pub fn machine(&self, id: &MachineId) -> Arc<dyn Machine> {
        if id.is_local() { self.local.clone() } else { self.ssh(id) }
    }

    /// The SSH machine for a host; created offline when first needed.
    pub fn ssh(&self, id: &MachineId) -> Arc<SshMachine> {
        let mut links = self.links.lock().unwrap();
        if let Some(l) = links.get(&id.0) { return l.machine.clone(); }
        let machine = Arc::new(SshMachine::new(id.clone()));
        let (want, rx) = watch::channel(false);
        let routes = Arc::new(Routes { hosts: self.hosts.clone(), vault: self.vault.clone(), once: self.once.clone(), file: self.dirs.config.join("hosts.json") });
        self.rt.spawn(supervise(machine.clone(), routes, self.known.clone(), Arc::new(Ask(self.notify.clone())), rx));
        self.rt.spawn(watch_state(machine.clone(), self.notify.clone(), self.monitor.subscribe()));
        links.insert(id.0.clone(), Link { machine: machine.clone(), want });
        machine
    }

    pub fn state(&self, id: &MachineId) -> ConnState {
        if id.is_local() { return ConnState::Online; }
        let l = self.links.lock().unwrap();
        l.get(&id.0).map_or(ConnState::Offline { error: None }, |l| l.machine.state.borrow().clone())
    }

    /// Connects, or retries at once when already waiting to.
    pub fn connect(&self, id: &MachineId) { self.want(id, true); }
    pub fn disconnect(&self, id: &MachineId) { self.want(id, false); }
    fn want(&self, id: &MachineId, v: bool) {
        if id.is_local() { return; }
        let m = self.ssh(id);
        if v {
            // Reflect the request at once instead of showing the last failure.
            m.state.send_if_modified(|s| {
                let offline = matches!(s, ConnState::Offline { .. });
                if offline { *s = ConnState::Connecting; }
                offline
            });
        }
        if let Some(l) = self.links.lock().unwrap().get(&id.0) { l.want.send_replace(v); }
    }
}

async fn watch_state(m: Arc<SshMachine>, notify: Notify, mut every: watch::Receiver<u64>) {
    let id = Machine::id(&*m).clone();
    let mut state = m.state.subscribe();
    loop {
        let s = state.borrow_and_update().clone();
        let online = s.online();
        notify(Event::State(id.clone(), s));
        let mut cpu: Option<CpuSample> = None;
        let mut first = true;
        loop {
            let secs = *every.borrow_and_update();
            tokio::select! {
                r = state.changed() => { if r.is_err() { return; } break; }
                r = every.changed() => if r.is_err() { return; },
                // Two quick samples give an early CPU reading.
                _ = tokio::time::sleep(std::time::Duration::from_secs(if first { 1 } else { secs })), if online && secs > 0 => {
                    let latency = m.ping().await.ok();
                    let (mut x, c) = crate::monitor::sample(&*m, cpu).await.unwrap_or_default();
                    first = cpu.is_none() && c.is_some();
                    cpu = c;
                    x.latency_ms = latency.map(|d| d.as_secs_f32() * 1000.0);
                    notify(Event::Metrics(id.clone(), x));
                }
            }
        }
    }
}

/// Collects streamed process output; a convenience for tests and tools.
pub async fn collect(mut rx: mpsc::Receiver<ProcEvent>) -> (Option<i32>, Vec<u8>) {
    let (mut code, mut out) = (None, Vec::new());
    while let Some(e) = rx.recv().await {
        match e { ProcEvent::Output(b) => out.extend(b), ProcEvent::Exit(c) => code = c }
    }
    (code, out)
}
