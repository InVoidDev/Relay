//! End-to-end tests against real OpenSSH servers run as the current user.
#![cfg(unix)]

use relay_core::document::{Document, Outcome, Reconcile};
use relay_core::engine::{Engine, Event, collect};
use relay_core::machine::*;
use relay_core::persist::Dirs;
use relay_core::ssh::*;
use relay_core::vault::{Identity, Secret, generate_ed25519, parse_key};
use relay_core::{search, sync, terminal, transfer};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server { child: Option<Child>, port: u16, dir: PathBuf }

fn sshd() -> Option<&'static str> {
    ["/usr/sbin/sshd", "/usr/bin/sshd"].into_iter().find(|p| Path::new(p).exists())
}

impl Server {
    /// `None` when OpenSSH is not installed.
    fn new(dir: &Path, name: &str, client_pub: &str) -> Option<Self> {
        sshd()?;
        let dir = dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth"), client_pub).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut s = Self { child: None, port, dir };
        s.new_host_key();
        s.start();
        Some(s)
    }
    fn new_host_key(&self) {
        let k = self.dir.join("host");
        let _ = std::fs::remove_file(&k);
        let _ = std::fs::remove_file(k.with_extension("pub"));
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&k).status().unwrap().success());
    }
    fn start(&mut self) {
        let d = self.dir.display();
        std::fs::write(self.dir.join("cfg"), format!(
            "Port {}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/auth\nStrictModes no\nUsePAM no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nPidFile none\nSubsystem sftp internal-sftp\n", self.port)).unwrap();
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
    fn stop(&mut self) {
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

struct Fx { dir: tempfile::TempDir, engine: Arc<Engine>, asked: Arc<AtomicUsize>, accept: Arc<Mutex<bool>>, public: String }

fn fixture() -> Fx {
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
    fn host(&self, id: &str, port: u16, jump: &[&str]) -> MachineId {
        self.engine.put_host(HostProfile {
            id: id.into(), name: id.into(), host: "127.0.0.1".into(), port, auth: Auth::Identity { id: "id".into() },
            jump: jump.iter().map(|s| s.to_string()).collect(), ..Default::default()
        }).unwrap();
        MachineId(id.into())
    }
    fn wait(&self, id: &MachineId, secs: u64, f: impl Fn(&ConnState) -> bool) -> ConnState {
        let t = Instant::now();
        loop {
            let s = self.engine.state(id);
            if f(&s) { return s; }
            assert!(t.elapsed() < Duration::from_secs(secs), "stuck in {s:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn up(&self, id: &MachineId) {
        self.engine.connect(id);
        let s = self.wait(id, 10, |s| matches!(s, ConnState::Online | ConnState::Offline { error: Some(_) }));
        assert_eq!(s, ConnState::Online);
    }
    fn data(&self, name: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p.to_str().unwrap().into()
    }
}

macro_rules! server { ($f:expr, $n:expr) => { match Server::new($f.dir.path(), $n, &$f.public) { Some(s) => s, None => { eprintln!("skipped: no sshd"); return } } } }

#[test]
fn files_commands_and_terminals() {
    let f = fixture();
    let s = server!(f, "a");
    let id = f.host("a", s.port, &[]);
    f.up(&id);
    let m = f.engine.machine(&id);
    let d = f.data("files");
    let p = |n: &str| format!("{d}/{n}");
    f.engine.rt.block_on(async {
        m.create_new(&p("run.sh"), b"one", Some(0o755)).await.unwrap();
        assert_eq!(m.create_new(&p("run.sh"), b"x", None).await, Err(FsError::Exists));
        let l = sync::load(&*m, &p("run.sh"), 100).await.unwrap();
        assert!(matches!(sync::save(&*m, &p("run.sh"), sync::Expect::Version(l.base.hash), b"two").await.unwrap(), sync::Saved::Ok(_)));
        assert_eq!(m.stat(&p("run.sh")).await.unwrap().mode, Some(0o755));
        assert!(matches!(sync::save(&*m, &p("run.sh"), sync::Expect::Version(l.base.hash), b"three").await.unwrap(), sync::Saved::Conflict(_)));
        assert_eq!(m.list(&d).await.unwrap().len(), 1, "temporary files remain");
        assert_eq!(m.stat(&p("nope")).await, Err(FsError::NotFound));
        m.mkdir(&p("dir")).await.unwrap();
        assert_eq!(m.mkdir(&p("dir")).await, Err(FsError::Exists));
        std::os::unix::fs::symlink(p("dir"), p("ln")).unwrap();
        m.rename(&p("run.sh"), &p("dir/é 'q'.sh")).await.unwrap();
        let l = m.list(&d).await.unwrap();
        assert_eq!(l.iter().map(|e| (e.name.as_str(), e.kind, e.symlink)).collect::<Vec<_>>(), [("dir", Kind::Dir, false), ("ln", Kind::Dir, true)]);
        // Deleting a link must leave its target alone.
        m.remove_tree(&p("ln")).await.unwrap();
        assert_eq!(m.list(&p("dir")).await.unwrap().len(), 1);

        let o = m.exec("echo out; echo \"it's \\\\ err\" >&2; exit 7").await.unwrap();
        assert_eq!((o.code, o.text().as_str(), o.err_text().as_str()), (Some(7), "out\n", "it's \\ err"));

        assert_eq!(search::list_files(&*m, &d, &[], 10).await.unwrap(), [p("dir/é 'q'.sh")]);
        let hits = Arc::new(Mutex::new(vec![]));
        let h = hits.clone();
        let q = search::Query { text: "TW".into(), ..Default::default() };
        search::grep(m.clone(), d.clone(), q, vec![], Default::default(), move |v| h.lock().unwrap().extend(v)).await.unwrap();
        assert_eq!(hits.lock().unwrap()[0].location, Location::new(id.clone(), p("dir/é 'q'.sh")));

        // Cancelling ends the whole process tree, not only the shell.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let marker = p("alive");
        let script = format!("echo go; (sleep 3; touch {marker}) & sleep 30; wait");
        let (m2, t) = (m.clone(), Instant::now());
        let j = tokio::spawn(async move { m2.spawn(&script, tx, stopped).await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        stop.send(true).unwrap();
        let (_, out) = collect(rx).await;
        j.await.unwrap().unwrap();
        assert_eq!(out, b"go\n");
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!Path::new(&marker).exists(), "a child process survived cancellation");

        let size = terminal::Size { cols: 90, rows: 20 };
        let mut t = terminal::Terminal::remote(&f.engine.ssh(&id), Some(&p("dir")), None, size, 100, Arc::new(|| {})).await.unwrap();
        t.resize(terminal::Size { cols: 101, rows: 21 });
        t.write("echo \"<$((6*7)) $PWD>\"; stty size\n");
        for _ in 0..150 {
            if t.screen().contains("21 101") { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let s = t.screen().replace('\n', "");
        assert!(s.contains(&format!("<42 {}>", p("dir"))) && s.contains("21 101"), "{}", t.screen());
    });
}

#[test]
fn transfers_between_two_servers_and_local() {
    let f = fixture();
    let (a, b) = (server!(f, "a"), server!(f, "b"));
    // `b` is reached through `a`.
    let (ia, ib) = (f.host("a", a.port, &[]), f.host("b", b.port, &["a"]));
    f.up(&ia);
    f.up(&ib);
    let d = f.data("t");
    std::fs::create_dir_all(format!("{d}/src/sub")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| ((i * 7) >> 3) as u8).collect();
    std::fs::write(format!("{d}/src/sub/big"), &big).unwrap();
    std::fs::write(format!("{d}/src/empty"), "").unwrap();
    let (l, a, b) = (f.engine.machine(&MachineId::local()), f.engine.machine(&ia), f.engine.machine(&ib));
    f.engine.rt.block_on(async {
        for (n, (x, y)) in [(l.clone(), a.clone()), (a.clone(), b.clone()), (b.clone(), l), (a.clone(), a)].into_iter().enumerate() {
            let p = transfer::Progress::default();
            transfer::copy(x, &format!("{d}/src"), y, &format!("{d}/o{n}"), &p).await.unwrap();
            assert_eq!(p.fraction(), 1.0);
            assert_eq!(std::fs::read(format!("{d}/o{n}/sub/big")).unwrap(), big);
            assert_eq!(std::fs::read(format!("{d}/o{n}/empty")).unwrap(), b"");
        }
    });
}

#[test]
fn host_keys_are_enforced() {
    let f = fixture();
    let mut s = server!(f, "a");
    let id = f.host("a", s.port, &[]);
    *f.accept.lock().unwrap() = false;
    f.engine.connect(&id);
    let e = f.wait(&id, 10, |s| matches!(s, ConnState::Offline { error: Some(_) }));
    assert!(format!("{e:?}").contains("declined"));
    *f.accept.lock().unwrap() = true;
    f.up(&id);
    f.engine.disconnect(&id);
    f.wait(&id, 5, |s| matches!(s, ConnState::Offline { .. }));
    f.up(&id);
    assert_eq!(f.asked.load(Ordering::SeqCst), 2, "a known key must not be asked about again");

    f.engine.disconnect(&id);
    s.stop();
    s.new_host_key();
    s.start();
    f.wait(&id, 5, |s| matches!(s, ConnState::Offline { .. }));
    f.engine.connect(&id);
    let e = f.wait(&id, 10, |s| matches!(s, ConnState::Offline { error: Some(_) }));
    assert!(format!("{e:?}").contains("HAS CHANGED"), "{e:?}");
    assert_eq!(f.asked.load(Ordering::SeqCst), 2, "a changed key must not be a simple prompt");
}

#[test]
fn interrupted_connection_recovers_and_synchronises() {
    let f = fixture();
    let mut s = server!(f, "a");
    let id = f.host("a", s.port, &[]);
    f.up(&id);
    let m = f.engine.machine(&id);
    let d = f.data("w");
    let path = |n: &str| format!("{d}/{n}");
    let names = ["clean", "pending", "conflict"];
    let mut docs: Vec<Document> = names.iter().map(|n| {
        std::fs::write(path(n), "one\ntwo\nthree\n").unwrap();
        let l = f.engine.rt.block_on(sync::load(&*m, &path(n), 1000)).unwrap();
        Document::from_loaded(Location::new(id.clone(), path(n)), l, None).unwrap()
    }).collect();

    s.stop();
    f.wait(&id, 20, |s| matches!(s, ConnState::Retrying { .. }));
    let t = Instant::now();
    assert_eq!(f.engine.rt.block_on(m.stat("/")), Err(FsError::Disconnected));
    assert!(t.elapsed() < Duration::from_millis(100), "offline operations must fail fast");
    for d in &mut docs[1..] {
        d.buffer.insert("mine ", relay_core::buffer::Group::Single);
        let j = d.save().unwrap().unwrap();
        let r = f.engine.rt.block_on(sync::save(&*m, &j.location.path, j.expect.clone(), &j.data));
        assert_eq!(d.finish_save(j, r), Outcome::Deferred);
    }
    std::fs::write(path("clean"), "one\ntwo\nTHREE\n").unwrap();
    std::fs::write(path("conflict"), "theirs one\ntwo\nthree\n").unwrap();
    s.start();
    f.wait(&id, 40, ConnState::online);

    let mut results = Vec::new();
    for (d, n) in docs.iter_mut().zip(names) {
        let now = f.engine.rt.block_on(sync::load(&*m, &path(n), 1000));
        results.push(match d.reconcile(now) {
            Reconcile::Save(j) => {
                let r = f.engine.rt.block_on(sync::save(&*m, &j.location.path, j.expect.clone(), &j.data));
                format!("{:?}", d.finish_save(*j, r))
            }
            r => format!("{r:?}"),
        });
    }
    assert_eq!(results, ["Refreshed", "Saved", "Conflict"]);
    assert_eq!(docs[0].buffer.text(), "one\ntwo\nTHREE\n");
    assert_eq!(std::fs::read_to_string(path("pending")).unwrap(), "mine one\ntwo\nthree\n");
    assert_eq!(std::fs::read_to_string(path("conflict")).unwrap(), "theirs one\ntwo\nthree\n");
    assert_eq!(docs[2].buffer.text(), "mine one\ntwo\nthree\n");
}

#[test]
fn ten_simultaneous_connections() {
    let f = fixture();
    let s = server!(f, "a");
    let ids: Vec<MachineId> = (0..10).map(|i| f.host(&format!("h{i}"), s.port, &[])).collect();
    // One prompt is enough: accept the key before the others connect.
    f.up(&ids[0]);
    ids.iter().for_each(|i| f.engine.connect(i));
    ids.iter().for_each(|i| drop(f.wait(i, 20, ConnState::online)));
    f.engine.rt.block_on(async {
        let ms: Vec<_> = ids.iter().map(|i| f.engine.machine(i)).collect();
        let r = futures::future::join_all(ms.iter().map(|m| m.exec("echo hi"))).await;
        assert!(r.iter().all(|r| r.as_ref().unwrap().text() == "hi\n"));
    });
}

#[test]
fn passphrase_protected_key_files_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let pass = Secret::new("pw");
    let key = generate_ed25519("k", Some(&pass)).unwrap();
    let public = parse_key(&key, Some(&pass)).unwrap().public_key().to_openssh().unwrap();
    let kf = dir.path().join("key");
    std::fs::write(&kf, key.expose()).unwrap();
    let Some(s) = Server::new(dir.path(), "a", &public) else { return };
    let titles = Arc::new(Mutex::new(vec![]));
    let t = titles.clone();
    let engine = Engine::new(Dirs::at(&dir.path().join("r")), Arc::new(move |e| {
        let Event::Ask { question, reply, .. } = e else { return };
        let a = match question {
            Question::HostKey { .. } => vec![],
            Question::Secrets { detail, .. } => {
                let mut t = t.lock().unwrap();
                t.push(detail);
                vec![Secret::new(if t.len() == 1 { "wrong" } else { "pw" })]
            }
        };
        let _ = reply.send(Some(a));
    })).unwrap();
    engine.put_host(HostProfile { id: "a".into(), host: "127.0.0.1".into(), port: s.port,
        auth: Auth::KeyFile { path: kf.to_str().unwrap().into() }, ..Default::default() }).unwrap();
    let id = MachineId("a".into());
    engine.connect(&id);
    let t = Instant::now();
    while !engine.state(&id).online() {
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", engine.state(&id));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*titles.lock().unwrap(), ["", "That passphrase was not correct."]);
}
