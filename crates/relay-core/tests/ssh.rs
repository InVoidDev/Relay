//! End-to-end tests against real OpenSSH servers run as the current user.
#![cfg(unix)]

mod common;
use common::{Server, fixture};
use relay_core::document::{Document, Outcome, Reconcile};
use relay_core::engine::{Engine, Event, collect};
use relay_core::machine::*;
use relay_core::persist::Dirs;
use relay_core::ssh::*;
use relay_core::vault::{Secret, generate_ed25519, parse_key};
use relay_core::{search, sync, terminal, transfer};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        assert!(matches!(sync::save(&*m, &p("run.sh"), sync::Expect::Version(l.base.hash, l.base.stat.size), b"two", None).await.unwrap(), sync::Saved::Ok(_)));
        assert_eq!(m.stat(&p("run.sh")).await.unwrap().mode, Some(0o755));
        assert!(matches!(sync::save(&*m, &p("run.sh"), sync::Expect::Version(l.base.hash, l.base.stat.size), b"three", None).await.unwrap(), sync::Saved::Conflict(_)));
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

        let o = m.exec(&Job::script("echo out; echo \"it's \\\\ err\" >&2; exit 7")).await.unwrap();
        assert_eq!((o.code, o.text().as_str(), o.err_text().as_str()), (Some(7), "out\n", "it's \\ err"));

        assert_eq!(search::list_files(&*m, &d, &[], 10).await.unwrap(), [p("dir/é 'q'.sh")]);
        let hits = Arc::new(Mutex::new(vec![]));
        let h = hits.clone();
        let q = search::Query { text: "TW".into(), ..Default::default() };
        search::grep(m.clone(), d.clone(), q, vec![], Default::default(), search::Budget::new(9999), move |v| h.lock().unwrap().extend(v)).await.unwrap();
        assert_eq!(hits.lock().unwrap()[0].location, Location::new(id.clone(), p("dir/é 'q'.sh")));

        // Cancelling ends the whole process tree, not only the shell.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let marker = p("alive");
        let script = format!("echo go; (sleep 3; touch {marker}) & sleep 30; wait");
        let (m2, t) = (m.clone(), Instant::now());
        let j = tokio::spawn(async move { m2.spawn(&Job::script(script), tx, stopped).await });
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

        // tmux must not take a server without a locale for one without UTF-8.
        if !std::process::Command::new("tmux").arg("-V").output().is_ok_and(|o| o.status.success()) { return; }
        let name = format!("relay-test-{}", std::process::id());
        let t = terminal::Terminal::remote(&f.engine.ssh(&id), None, Some(&name), size, 100, Arc::new(|| {})).await.unwrap();
        t.write("echo 'déjà 漢'\n");
        let mut seen = false;
        for _ in 0..250 {
            seen = t.screen().matches("déjà 漢").count() >= 2;
            if seen { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let s = t.screen();
        m.exec(&Job::program("tmux", ["kill-session", "-t", &format!("={name}")])).await.unwrap();
        assert!(seen, "{s}");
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
            transfer::copy(x, &format!("{d}/src"), y, &format!("{d}/o{n}"), transfer::Links::Refuse, &p).await.unwrap();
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
        let j = d.save().unwrap();
        let r = f.engine.rt.block_on(sync::save(&*m, &j.location.path, j.expect.clone(), &j.data().unwrap(), None));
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
                let r = f.engine.rt.block_on(sync::save(&*m, &j.location.path, j.expect.clone(), &j.data().unwrap(), None));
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
        let job = Job::script("echo hi");
        let r = futures::future::join_all(ms.iter().map(|m| m.exec(&job))).await;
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
    let asked = titles.clone();
    let engine = Engine::new(Dirs::at(&dir.path().join("r")), Arc::new(move |e| {
        let Event::Ask { question, reply, .. } = e else { return };
        let a = match question {
            Question::HostKey { .. } => vec![],
            Question::Secrets { detail, .. } => {
                let mut t = asked.lock().unwrap();
                t.push(detail);
                vec![Secret::new(if t.len() == 1 { "wrong" } else { "pw" })]
            }
            Question::Server { .. } => return,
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
