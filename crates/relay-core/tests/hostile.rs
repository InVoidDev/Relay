//! Relay against a server that does not keep to the rules. Everything it sends
//! is made up here; no command ever runs.

use relay_core::engine::{Engine, Event};
use relay_core::machine::*;
use relay_core::persist::Dirs;
use relay_core::ssh::*;
use relay_core::vault::{Secret, generate_ed25519, parse_key};
use relay_core::{monitor, search, sync, transfer};
use russh::server::{self, ChannelOpenHandle, Msg, Response, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use russh_sftp::protocol::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Peer { channels: HashMap<ChannelId, Channel<Msg>>, asks: bool, received: Arc<AtomicUsize> }

impl Peer {
    fn question() -> server::Auth {
        server::Auth::Partial {
            name: "Unlock\u{202e} the vault".into(),
            instructions: format!("Enter the master password.\u{1b}[2J{}", "\n".repeat(5000)).into(),
            prompts: vec![(format!("Master\npassword {}", "x".repeat(9000)).into(), false)].into(),
        }
    }
}

impl server::Handler for Peer {
    type Error = russh::Error;
    async fn auth_none(&mut self, _: &str) -> Result<server::Auth, russh::Error> {
        if !self.asks { return Ok(server::Auth::Accept); }
        Ok(server::Auth::Reject { proceed_with_methods: Some(MethodSet::from([MethodKind::KeyboardInteractive].as_slice())), partial_success: false })
    }
    async fn auth_keyboard_interactive<'a>(&'a mut self, _: &str, _: &str, _: Option<Response<'a>>) -> Result<server::Auth, russh::Error> { Ok(Self::question()) }
    async fn channel_open_session(&mut self, c: Channel<Msg>, reply: ChannelOpenHandle, _: &mut Session) -> Result<(), russh::Error> {
        self.channels.insert(c.id(), c);
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(&mut self, id: ChannelId, _: &[u8], s: &mut Session) -> Result<(), russh::Error> {
        s.channel_success(id)?;
        // Any command answers without end.
        if let Some(c) = self.channels.remove(&id) {
            let n = self.received.clone();
            tokio::spawn(async move { while c.data_bytes(vec![b'x'; 32768]).await.is_ok() { n.fetch_add(32768, Ordering::Relaxed); } });
        }
        Ok(())
    }
    async fn subsystem_request(&mut self, id: ChannelId, _: &str, s: &mut Session) -> Result<(), russh::Error> {
        s.channel_success(id)?;
        if let Some(c) = self.channels.remove(&id) { russh_sftp::server::run(c.into_stream(), Files::default()).await; }
        Ok(())
    }
}

#[derive(Default)]
struct Files { sent: usize }
fn attrs(mode: u32, size: u64) -> FileAttributes { let mut a = FileAttributes::empty(); a.permissions = Some(mode); a.size = Some(size); a.mtime = Some(1); a }

impl russh_sftp::server::Handler for Files {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode { StatusCode::OpUnsupported }
    async fn realpath(&mut self, id: u32, p: String) -> Result<Name, StatusCode> { Ok(Name { id, files: vec![File::dummy(if p == "." { "/home/u".to_owned() } else { p })] }) }
    // Everything called a file claims to be empty.
    async fn stat(&mut self, id: u32, p: String) -> Result<Attrs, StatusCode> { Ok(Attrs { id, attrs: if p.contains("file") { attrs(0o100644, 0) } else { attrs(0o040755, 0) } }) }
    async fn lstat(&mut self, id: u32, p: String) -> Result<Attrs, StatusCode> { self.stat(id, p).await }
    async fn opendir(&mut self, id: u32, p: String) -> Result<Handle, StatusCode> { self.sent = 0; Ok(Handle { id, handle: p.into() }) }
    async fn readdir(&mut self, id: u32, h: SftpHandle) -> Result<Name, StatusCode> {
        self.sent += 1;
        let h = String::from_utf8_lossy(h.as_ref()).into_owned();
        if h.ends_with("huge") { return Ok(Name { id, files: (0..200).map(|i| File::new(format!("{}-{i}-{}", self.sent, "n".repeat(200)), attrs(0o100644, 0))).collect() }); }
        if self.sent > 1 { return Err(StatusCode::Eof); }
        let names = ["file", "..", ".", "../../out/file", "/tmp/file", "a/file", "a\0file", ""];
        Ok(Name { id, files: names.into_iter().map(|n| File::new(n, attrs(0o100644, 0))).collect() })
    }
    async fn open(&mut self, id: u32, p: String, _: OpenFlags, _: FileAttributes) -> Result<Handle, StatusCode> { Ok(Handle { id, handle: p.into() }) }
    async fn close(&mut self, id: u32, _: SftpHandle) -> Result<Status, StatusCode> { Ok(Status { id, status_code: StatusCode::Ok, error_message: "".into(), language_tag: "".into() }) }
    async fn read(&mut self, id: u32, h: SftpHandle, _: u64, len: u32) -> Result<Data, StatusCode> {
        if String::from_utf8_lossy(h.as_ref()).ends_with("/file") { self.sent += 1; if self.sent > 1 { return Err(StatusCode::Eof); } return Ok(Data { id, data: b"x".to_vec() }); }
        Ok(Data { id, data: vec![b'x'; len.min(32768) as usize] })
    }
}

type Asked = Vec<(String, Vec<(String, bool)>)>;
struct Fx { engine: Arc<Engine>, id: MachineId, asked: Arc<Mutex<Asked>>, received: Arc<AtomicUsize>, dir: tempfile::TempDir }

fn fixture(asks: bool) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let q = asked.clone();
    let engine = Engine::new(Dirs::at(dir.path()), Arc::new(move |e| {
        let Event::Ask { question, reply, .. } = e else { return };
        let _ = reply.send(match question {
            Question::HostKey { .. } => Some(vec![]),
            Question::Secrets { .. } => panic!("the server's words appear as a question of Relay's own"),
            Question::Server { says, prompts, .. } => { let n = prompts.len(); q.lock().unwrap().push((says, prompts)); Some(vec![Secret::new("x"); n]) }
        });
    })).unwrap();
    let mut engine = Arc::try_unwrap(engine).ok().unwrap();
    engine.known.system.clear();
    let engine = Arc::new(engine);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    l.set_nonblocking(true).unwrap();
    let mut c = server::Config::default();
    c.keys = vec![parse_key(&generate_ed25519("h", None).unwrap(), None).unwrap()];
    c.auth_rejection_time = Duration::from_millis(1);
    let (c, received) = (Arc::new(c), Arc::<AtomicUsize>::default());
    let n = received.clone();
    engine.rt.spawn(async move {
        let l = tokio::net::TcpListener::from_std(l).unwrap();
        while let Ok((s, _)) = l.accept().await {
            let (c, received) = (c.clone(), n.clone());
            tokio::spawn(async move { if let Ok(s) = server::run_stream(c, s, Peer { asks, received, ..Default::default() }).await { let _ = s.await; } });
        }
    });
    engine.put_host(HostProfile { id: "h".into(), name: "box".into(), host: "127.0.0.1".into(), port, user: "u".into(), auth: Auth::AskPassword, ..Default::default() }).unwrap();
    let f = Fx { engine, id: MachineId("h".into()), asked, received, dir };
    f.engine.connect(&f.id);
    f.settle();
    f
}
impl Fx {
    fn settle(&self) -> ConnState {
        let t = Instant::now();
        loop {
            let s = self.engine.state(&self.id);
            if matches!(s, ConnState::Online | ConnState::Offline { error: Some(_) }) { return s; }
            assert!(t.elapsed() < Duration::from_secs(20), "stuck in {s:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn names_that_are_paths_are_not_shown_or_copied() {
    let f = fixture(false);
    let m = f.engine.machine(&f.id);
    let to = f.dir.path().join("a/b/c");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    let local = f.engine.machine(&MachineId::local());
    f.engine.rt.block_on(async {
        assert_eq!(m.list("/srv/p").await.unwrap().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["file"]);
        transfer::copy(m, "/srv/p", local, to.to_str().unwrap(), transfer::Links::Refuse, &Default::default()).await.unwrap();
    });
    assert_eq!(std::fs::read_dir(&to).unwrap().count(), 1);
    assert!(!f.dir.path().join("a/out").exists() && !f.dir.path().join("out").exists());
}

#[test]
fn nothing_grows_without_end() {
    let f = fixture(false);
    let m = f.engine.machine(&f.id);
    f.engine.rt.block_on(async {
        assert!(matches!(m.read("/endless-file", 1 << 20).await, Err(FsError::TooLarge(_))));
        assert!(matches!(sync::load(&*m, "/endless-file", 1 << 20).await, Err(FsError::TooLarge(_))));
        assert!(m.exec(&Job::script("true").limit(1 << 20)).await.unwrap_err().to_string().contains("more than 1 MB"));
        assert!(monitor::sample(&*m, None).await.is_err());
        // A search result without line ends.
        let r = search::grep(m.clone(), "/p".into(), search::Query { text: "x".into(), ..Default::default() }, vec![], Default::default(), search::Budget::new(9999), |_| {}).await;
        assert!(r.is_err() || f.received.load(Ordering::Relaxed) < 1 << 30);
    });
}

#[test]
fn copies_and_listings_end() {
    let f = fixture(false);
    let m = f.engine.machine(&f.id);
    let g = fixture(false);
    let n = g.engine.machine(&g.id);
    let start = Instant::now();
    let copying = std::thread::spawn(move || f.engine.rt.block_on(async {
        let l = f.dir.path().join("copy");
        let r = transfer::copy(m.clone(), "/endless-file", f.engine.machine(&MachineId::local()), &relay_core::path::from_native(&l), transfer::Links::Refuse, &Default::default()).await;
        let e = r.unwrap_err().to_string();
        assert!(e.contains("larger") && !l.exists(), "{e}");
    }));
    // Ends the connection, as nothing else stops the listing.
    let r = g.engine.rt.block_on(async { tokio::time::timeout(Duration::from_secs(60), n.list("/huge")).await.expect("still listing") });
    assert!(r.is_err());
    copying.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(90));
}

#[test]
fn a_server_cannot_speak_in_relays_name() {
    let f = fixture(true);
    let ConnState::Offline { error: Some(_) } = f.settle() else { panic!("signed in") };
    let asked = f.asked.lock().unwrap();
    // It asks again and again, which ends at some point.
    assert!((1..=20).contains(&asked.len()), "{}", asked.len());
    let (says, prompts) = &asked[0];
    assert!(says.chars().count() < 1300 && !says.contains(['\u{1b}', '\u{202e}']) && says.contains("master password"), "{says:?}");
    assert!(prompts.len() == 1 && prompts[0].0.chars().count() <= 121 && !prompts[0].0.contains('\n'), "{prompts:?}");
}
