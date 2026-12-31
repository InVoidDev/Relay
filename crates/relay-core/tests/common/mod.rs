//! A real OpenSSH server run as the current user. SFTP starts in `home`
//! inside its folder. Also used by the tests of the application.
#![allow(dead_code)]

use relay_core::engine::{Engine, Event};
use relay_core::machine::*;
use relay_core::persist::Dirs;
use relay_core::ssh::*;
use relay_core::vault::{Identity, generate_ed25519, parse_key};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Server { child: Option<Child>, pub port: u16, pub dir: PathBuf, pub extra: String }

pub fn sshd() -> Option<&'static str> {
    let p = ["/usr/sbin/sshd", "/usr/bin/sshd"].into_iter().find(|p| Path::new(p).exists());
    if p.is_none() { skip("sshd"); }
    p
}

/// Says that a test cannot run here. Where the program is meant to be there,
/// as in the release builds, it fails instead: `RELAY_REQUIRE=sshd,tex,browser`.
pub fn skip(what: &str) {
    assert!(!std::env::var("RELAY_REQUIRE").unwrap_or_default().split(',').any(|w| w == what), "{what} is missing");
    eprintln!("SKIPPED: {what} is not installed");
}

impl Server {
    /// `None` when OpenSSH is not installed.
    pub fn new(dir: &Path, name: &str, client_pub: &str) -> Option<Self> {
        sshd()?;
        let dir = dir.join(name);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("auth"), client_pub).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut s = Self { child: None, port, dir, extra: String::new() };
        s.new_host_key();
        s.start();
        Some(s)
    }
    pub fn new_host_key(&self) {
        let k = self.dir.join("host");
        let _ = std::fs::remove_file(&k);
        let _ = std::fs::remove_file(k.with_extension("pub"));
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&k).status().unwrap().success());
    }
    pub fn start(&mut self) {
        let d = self.dir.display();
        std::fs::write(self.dir.join("cfg"), format!(
            "Port {}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/auth\nStrictModes no\nUsePAM no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nPidFile none\nSubsystem sftp internal-sftp -d {d}/home\n{}", self.port, self.extra)).unwrap();
        let c = Command::new(sshd().unwrap()).args(["-D", "-e", "-f"]).arg(self.dir.join("cfg"))
            .stderr(std::fs::File::create(self.dir.join("log")).unwrap()).stdin(Stdio::null()).spawn().unwrap();
        self.child = Some(c);
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5), "{}", std::fs::read_to_string(self.dir.join("log")).unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Kills the listener and every session process it spawned.
    pub fn stop(&mut self) {
        let Some(mut c) = self.child.take() else { return };
        fn kill(pid: u32) {
            let out = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
            for p in String::from_utf8_lossy(&out.stdout).split_whitespace() { kill(p.parse().unwrap()); }
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).stderr(Stdio::null()).status();
        }
        kill(c.id());
        let _ = c.wait();
    }
}
impl Drop for Server { fn drop(&mut self) { self.stop() } }

/// An engine with its own settings, an open vault and one key.
pub struct Fx { pub dir: tempfile::TempDir, pub engine: Arc<Engine>, pub asked: Arc<AtomicUsize>, pub accept: Arc<Mutex<bool>>, pub public: String }

pub fn fixture() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let accept = Arc::new(Mutex::new(true));
    let (a, ok) = (asked.clone(), accept.clone());
    let engine = Engine::new(Dirs::at(&dir.path().join("relay")), Arc::new(move |e| {
        if let Event::Ask { question, reply, .. } = e {
            a.fetch_add(1, Ordering::SeqCst);
            assert!(matches!(question, Question::HostKey { .. }), "{question:?}");
            let _ = reply.send(ok.lock().unwrap().then(Vec::new));
        }
    })).unwrap();
    // Tests must not consult the developer's own files.
    let mut engine = Arc::try_unwrap(engine).ok().unwrap();
    engine.known.system.clear();
    let engine = Arc::new(engine);
    let key = generate_ed25519("test", None).unwrap();
    let public = parse_key(&key, None).unwrap().public_key().to_openssh().unwrap();
    let mut v = engine.vault.lock().unwrap();
    v.create("m").unwrap();
    v.put_identity(Identity { id: "id".into(), private_key: Some(key), ..Default::default() }).unwrap();
    drop(v);
    Fx { dir, engine, asked, accept, public }
}

impl Fx {
    pub fn host(&self, id: &str, port: u16, jump: &[&str]) -> MachineId {
        self.engine.put_host(HostProfile {
            id: id.into(), name: id.into(), host: "127.0.0.1".into(), port, auth: Auth::Identity { id: "id".into() },
            jump: jump.iter().map(|s| s.to_string()).collect(), ..Default::default()
        }).unwrap();
        MachineId(id.into())
    }
    pub fn wait(&self, id: &MachineId, secs: u64, f: impl Fn(&ConnState) -> bool) -> ConnState {
        let t = Instant::now();
        loop {
            let s = self.engine.state(id);
            if f(&s) { return s; }
            assert!(t.elapsed() < Duration::from_secs(secs), "stuck in {s:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    pub fn up(&self, id: &MachineId) {
        self.engine.connect(id);
        let s = self.wait(id, 10, |s| matches!(s, ConnState::Online | ConnState::Offline { error: Some(_) }));
        assert_eq!(s, ConnState::Online);
    }
    pub fn data(&self, name: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_str().unwrap().into()
    }
}
