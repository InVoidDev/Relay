//! Password and challenge-response sign-in, against an SSH server inside the
//! test: OpenSSH would only accept the real passwords of system users.

use relay_core::engine::{Engine, Event};
use relay_core::machine::MachineId;
use relay_core::persist::Dirs;
use relay_core::ssh::*;
use relay_core::vault::{Secret, generate_ed25519, parse_key};
use russh::server::{self, ChannelOpenHandle, Msg, Response, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PASSWORD: &str = "correct horse";

#[derive(Default)]
struct Peer { channels: HashMap<ChannelId, Channel<Msg>>, tried: Arc<Mutex<Vec<String>>> }

impl server::Handler for Peer {
    type Error = russh::Error;
    async fn auth_password(&mut self, user: &str, password: &str) -> Result<server::Auth, russh::Error> {
        self.tried.lock().unwrap().push(password.into());
        Ok(if user == "ada" && password == PASSWORD { server::Auth::Accept } else {
            // Like OpenSSH, keep offering the method after a refusal.
            server::Auth::Reject { proceed_with_methods: Some(MethodSet::from([MethodKind::Password].as_slice())), partial_success: false }
        })
    }
    async fn auth_keyboard_interactive<'a>(&'a mut self, _: &str, _: &str, r: Option<Response<'a>>) -> Result<server::Auth, russh::Error> {
        let Some(r) = r else {
            return Ok(server::Auth::Partial { name: "".into(), instructions: "Two steps".into(), prompts: vec![("Password: ".into(), false), ("Code: ".into(), true)].into() });
        };
        let a: Vec<_> = r.map(|b| b.to_vec()).collect();
        Ok(if a == [PASSWORD.as_bytes(), b"123456"] { server::Auth::Accept } else { server::Auth::reject() })
    }
    async fn channel_open_session(&mut self, c: Channel<Msg>, reply: ChannelOpenHandle, _: &mut Session) -> Result<(), russh::Error> {
        self.channels.insert(c.id(), c);
        reply.accept().await;
        Ok(())
    }
    async fn subsystem_request(&mut self, id: ChannelId, _: &str, s: &mut Session) -> Result<(), russh::Error> {
        s.channel_success(id)?;
        if let Some(c) = self.channels.remove(&id) { russh_sftp::server::run(c.into_stream(), Files).await; }
        Ok(())
    }
}

struct Files;
impl russh_sftp::server::Handler for Files {
    type Error = russh_sftp::protocol::StatusCode;
    fn unimplemented(&self) -> Self::Error { russh_sftp::protocol::StatusCode::OpUnsupported }
}

struct Fx { engine: Arc<Engine>, questions: Arc<Mutex<Vec<String>>>, tried: Arc<Mutex<Vec<String>>>, id: MachineId, _dir: tempfile::TempDir }

/// `answers` are given to the prompts in order; running out means cancelling.
fn fixture(method: MethodKind, auth: Auth, answers: &[&[&str]]) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let questions = Arc::new(Mutex::new(Vec::new()));
    let queue: Mutex<VecDeque<Vec<Secret>>> = Mutex::new(answers.iter().map(|a| a.iter().map(|s| Secret::new(*s)).collect()).collect());
    let q = questions.clone();
    let engine = Engine::new(Dirs::at(dir.path()), Arc::new(move |e| {
        let Event::Ask { question, reply, .. } = e else { return };
        let _ = reply.send(match question {
            Question::HostKey { .. } => Some(vec![]),
            Question::Secrets { title, detail, prompts } => {
                q.lock().unwrap().push(format!("{title}|{detail}|{}", prompts.len()));
                queue.lock().unwrap().pop_front()
            }
            Question::Server { user, says, prompts } => {
                q.lock().unwrap().push(format!("server for {user}|{says}|{}", prompts.iter().map(|p| p.0.as_str()).collect::<Vec<_>>().join(",")));
                queue.lock().unwrap().pop_front()
            }
        });
    })).unwrap();
    let mut engine = Arc::try_unwrap(engine).ok().unwrap();
    engine.known.system.clear();
    let engine = Arc::new(engine);

    let tried = Arc::new(Mutex::new(Vec::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let mut methods = MethodSet::empty();
    methods.push(method);
    let mut config = server::Config::default();
    config.methods = methods;
    config.auth_rejection_time = Duration::from_millis(1);
    config.keys = vec![parse_key(&generate_ed25519("host", None).unwrap(), None).unwrap()];
    let config = Arc::new(config);
    let t = tried.clone();
    engine.rt.spawn(async move {
        let l = tokio::net::TcpListener::from_std(listener).unwrap();
        while let Ok((s, _)) = l.accept().await {
            let peer = Peer { tried: t.clone(), ..Default::default() };
            let config = config.clone();
            tokio::spawn(async move { if let Ok(s) = server::run_stream(config, s, peer).await { let _ = s.await; } });
        }
    });
    engine.put_host(HostProfile { id: "h".into(), name: "box".into(), host: "127.0.0.1".into(), port, user: "ada".into(), auth, ..Default::default() }).unwrap();
    Fx { engine, questions, tried, id: MachineId("h".into()), _dir: dir }
}

impl Fx {
    fn connect(&self) -> ConnState {
        self.engine.connect(&self.id);
        let t = Instant::now();
        loop {
            let s = self.engine.state(&self.id);
            if matches!(s, ConnState::Online | ConnState::Offline { error: Some(_) }) { return s; }
            assert!(t.elapsed() < Duration::from_secs(10), "stuck in {s:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_mistyped_password_is_asked_again() {
    let f = fixture(MethodKind::Password, Auth::AskPassword, &[&["wrong"], &[PASSWORD]]);
    assert_eq!(f.connect(), ConnState::Online);
    let q = f.questions.lock().unwrap();
    assert_eq!(*q, ["Password for ada@box||1", "Password for ada@box|That password was not accepted.|1"]);
}

#[test]
fn a_saved_password_needs_no_question() {
    let f = fixture(MethodKind::Password, Auth::SavedPassword, &[]);
    let mut v = f.engine.vault.lock().unwrap();
    v.create("master password").unwrap();
    v.set_password("h", &f.engine.host("h").unwrap().endpoint(), Secret::new(PASSWORD)).unwrap();
    drop(v);
    assert_eq!(f.connect(), ConnState::Online);
    assert!(f.questions.lock().unwrap().is_empty());
}

#[test]
fn refusals_end_and_never_reveal_the_password() {
    let f = fixture(MethodKind::Password, Auth::AskPassword, &[&["hunter2"], &["hunter2"], &["hunter2"], &["hunter2"]]);
    let ConnState::Offline { error: Some(e) } = f.connect() else { panic!() };
    assert_eq!(f.tried.lock().unwrap().len(), 3);
    assert!(!format!("{e:?}{e}").contains("hunter2"), "{e}");
}

#[test]
fn several_prompts_are_asked_together() {
    let f = fixture(MethodKind::KeyboardInteractive, Auth::AskPassword, &[&[PASSWORD, "123456"]]);
    assert_eq!(f.connect(), ConnState::Online);
    assert_eq!(*f.questions.lock().unwrap(), ["server for ada|Two steps|Password:,Code:"]);
}

#[test]
fn a_typed_password_is_used_once() {
    let f = fixture(MethodKind::Password, Auth::AskPassword, &[&[PASSWORD]]);
    f.engine.password_once("h", Some(Secret::new(PASSWORD)));
    assert_eq!(f.connect(), ConnState::Online);
    assert!(f.questions.lock().unwrap().is_empty());
    f.engine.disconnect(&f.id);
    let t = Instant::now();
    while f.engine.state(&f.id).online() { assert!(t.elapsed() < Duration::from_secs(5)); std::thread::sleep(Duration::from_millis(5)); }
    assert_eq!(f.connect(), ConnState::Online);
    assert_eq!(f.questions.lock().unwrap().len(), 1);
    let stored = std::fs::read_to_string(f.engine.dirs.config.join("hosts.json")).unwrap();
    assert!(!stored.contains(PASSWORD));
}

#[test]
fn the_method_that_worked_is_remembered() {
    // As saved by earlier versions, whose "Automatic" is no longer offered.
    let f = fixture(MethodKind::Password, Auth::Default, &[&[PASSWORD]]);
    let file = f.engine.dirs.config.join("hosts.json");
    assert!(std::fs::read_to_string(&file).unwrap().contains("\"default\""));
    assert_eq!(f.connect(), ConnState::Online);
    assert_eq!(f.engine.host("h").unwrap().auth, Auth::AskPassword);
    let saved: Vec<HostProfile> = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved, f.engine.hosts());
}

#[test]
fn a_saved_password_never_goes_to_another_place() {
    let f = fixture(MethodKind::Password, Auth::SavedPassword, &[]);
    let old = f.engine.host("h").unwrap();
    {
        let mut v = f.engine.vault.lock().unwrap();
        v.create("master password").unwrap();
        v.set_password("h", &old.endpoint(), Secret::new(PASSWORD)).unwrap();
    }
    assert_eq!(f.connect(), ConnState::Online);
    f.tried.lock().unwrap().clear();
    // Another account, or the same computer under another name: what is
    // connected ends, and the password stays here. The user is asked instead.
    for h in [HostProfile { user: "eve".into(), ..old.clone() }, HostProfile { host: "localhost".into(), ..old.clone() }] {
        f.engine.put_host(h).unwrap();
        let t = Instant::now();
        while f.engine.state(&f.id).online() { assert!(t.elapsed() < Duration::from_secs(5), "still connected to the old place"); std::thread::sleep(Duration::from_millis(5)); }
        f.questions.lock().unwrap().clear();
        assert!(matches!(f.connect(), ConnState::Offline { .. }));
        assert_eq!((f.questions.lock().unwrap().len(), f.tried.lock().unwrap().len()), (1, 0));
    }
    // Back at the place it was saved for, it is used again.
    f.engine.put_host(old.clone()).unwrap();
    assert_eq!(f.connect(), ConnState::Online);
    // The place cannot be changed where the password cannot be tied to the old one.
    f.engine.vault.lock().unwrap().lock();
    assert!(f.engine.put_host(HostProfile { host: "localhost".into(), ..old.clone() }).is_err());
    assert_eq!(f.engine.host("h").unwrap(), old);
    f.engine.put_host(HostProfile { name: "new name".into(), ..old }).unwrap();
}

#[test]
fn a_password_for_one_connection_belongs_to_its_place() {
    let f = fixture(MethodKind::Password, Auth::AskPassword, &[]);
    let old = f.engine.host("h").unwrap();
    f.engine.password_once("h", Some(Secret::new(PASSWORD)));
    f.engine.put_host(HostProfile { host: "localhost".into(), ..old.clone() }).unwrap();
    f.engine.put_host(old).unwrap();
    f.connect();
    assert!(f.tried.lock().unwrap().is_empty());
}

#[test]
fn a_server_list_that_cannot_be_written_stays_as_it_is() {
    let f = fixture(MethodKind::Password, Auth::AskPassword, &[]);
    let file = f._dir.path().join("config/hosts.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let before = f.engine.hosts();
    assert!(f.engine.put_host(HostProfile { name: "other".into(), ..before[0].clone() }).is_err());
    assert!(f.engine.remove_host("h").is_err());
    assert_eq!(f.engine.hosts(), before);
}
