//! One running Relay per user; later invocations hand over their arguments.
//!
//! On Unix they meet at a socket in a folder that only this user can enter.
//! Elsewhere, or if its path is too long for a socket, they use a local port.
//! Everyone on the computer can connect to that, or wait there after Relay has
//! ended, so both sides first show that they can read the user's own files.

use relay_core::persist::{Dirs, proof, write_atomic};
use relay_core::vault::new_id;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Nobody needs longer to say what they want.
const PATIENCE: Duration = Duration::from_secs(3);
const MAX_AT_ONCE: usize = 16;

/// A connection read line by line, within a time limit for all of it.
struct Talk<S> { s: S, rest: Vec<u8>, end: Instant }
impl<S: Read + Write> Talk<S> {
    /// The stream must have a short timeout of its own.
    fn new(s: S) -> Self { Self { s, rest: Vec::new(), end: Instant::now() + PATIENCE } }
    fn say(&mut self, t: &str) -> Option<()> { self.s.write_all(format!("{t}\n").as_bytes()).ok() }
    fn hear(&mut self) -> Option<String> {
        let mut b = [0; 4096];
        loop {
            if let Some(i) = self.rest.iter().position(|b| *b == b'\n') {
                let line = String::from_utf8(self.rest.drain(..=i).take(i).collect()).ok();
                return line;
            }
            if self.rest.len() > 1 << 20 || Instant::now() > self.end { return None; }
            match self.s.read(&mut b) {
                Ok(0) => return None,
                Ok(n) => self.rest.extend(&b[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(_) => return None,
            }
        }
    }
}

const TICK: Option<Duration> = Some(Duration::from_millis(200));

/// Gives `args` to the running instance. False if there is none.
pub fn forward(dirs: &Dirs, args: &[String]) -> bool {
    #[cfg(unix)]
    if let Ok(s) = std::os::unix::net::UnixStream::connect(socket(dirs)) {
        let _ = (s.set_read_timeout(TICK), s.set_write_timeout(Some(PATIENCE)));
        if hand_over(&mut Talk::new(s), None, args).is_some() { return true; }
    }
    let Ok(s) = std::fs::read_to_string(dirs.state.join("instance")) else { return false };
    let mut s = s.split_whitespace();
    let (Some(port), Some(token), version) = (s.next().and_then(|p| p.parse::<u16>().ok()), s.next(), s.next()) else { return false };
    let Ok(c) = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_millis(500)) else { return false };
    let _ = (c.set_read_timeout(TICK), c.set_write_timeout(Some(PATIENCE)));
    let mut t = Talk::new(c);
    // A running version from before this exchange expects the token itself.
    if version.is_none() { return t.say(token).and_then(|_| hand_over(&mut t, None, args)).is_some(); }
    hand_over(&mut t, Some(token), args).is_some()
}

fn hand_over<S: Read + Write>(t: &mut Talk<S>, token: Option<&str>, args: &[String]) -> Option<()> {
    if let Some(k) = token {
        let mine = new_id();
        t.say(&mine)?;
        let (theirs, shown) = (t.hear()?, t.hear()?);
        if shown != proof(k, "relay", &mine) { return None; }
        t.say(&proof(k, "caller", &theirs))?;
    }
    t.say(&serde_json::to_string(args).ok()?)?;
    (t.hear()? == "ok").then_some(())
}

fn receive<S: Read + Write>(t: &mut Talk<S>, token: Option<&str>, on: &dyn Fn(Vec<String>)) -> Option<()> {
    if let Some(k) = token {
        let theirs = t.hear()?;
        let mine = new_id();
        t.say(&mine)?;
        t.say(&proof(k, "relay", &theirs))?;
        if t.hear()? != proof(k, "caller", &mine) { return None; }
    }
    on(serde_json::from_str(&t.hear()?).ok()?);
    t.say("ok")
}

#[cfg(unix)]
fn socket(dirs: &Dirs) -> std::path::PathBuf { dirs.state.join("socket") }

/// Accepts arguments from later invocations.
pub fn listen(dirs: &Dirs, on: impl Fn(Vec<String>) + Send + Sync + 'static) -> std::io::Result<()> {
    let on: Arc<dyn Fn(Vec<String>) + Send + Sync> = Arc::new(on);
    #[cfg(unix)]
    {
        let path = socket(dirs);
        // Left behind by an instance that no longer answers.
        let _ = std::fs::remove_file(&path);
        if let Ok(l) = std::os::unix::net::UnixListener::bind(&path) {
            let _ = std::fs::remove_file(dirs.state.join("instance"));
            return serve(move || { let s = l.accept()?.0; s.set_read_timeout(TICK)?; s.set_write_timeout(Some(PATIENCE))?; Ok(s) }, None, on);
        }
    }
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = format!("{}{}", new_id(), new_id());
    write_atomic(&dirs.state.join("instance"), format!("{} {token} 2", l.local_addr()?.port()).as_bytes())?;
    serve(move || { let s = l.accept()?.0; s.set_read_timeout(TICK)?; s.set_write_timeout(Some(PATIENCE))?; Ok(s) }, Some(token), on)
}

/// Each connection has a thread, so that a silent one keeps nobody waiting.
fn serve<S: Read + Write + Send + 'static>(accept: impl Fn() -> std::io::Result<S> + Send + 'static, token: Option<String>, on: Arc<dyn Fn(Vec<String>) + Send + Sync>) -> std::io::Result<()> {
    let busy = Arc::<AtomicUsize>::default();
    std::thread::Builder::new().name("instance".into()).spawn(move || loop {
        let Ok(s) = accept() else { std::thread::sleep(Duration::from_millis(50)); continue };
        if busy.fetch_add(1, Ordering::Relaxed) >= MAX_AT_ONCE { busy.fetch_sub(1, Ordering::Relaxed); continue; }
        let (busy2, token, on) = (busy.clone(), token.clone(), on.clone());
        let started = std::thread::Builder::new().name("instance caller".into()).spawn(move || { receive(&mut Talk::new(s), token.as_deref(), &*on); busy2.fetch_sub(1, Ordering::Relaxed); });
        if started.is_err() { busy.fetch_sub(1, Ordering::Relaxed); }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(long: bool) -> Dirs {
        let d = Dirs::at(&std::env::temp_dir().join(format!("relay-instance-{}{}", new_id(), if long { "x".repeat(100) } else { String::new() })));
        d.create().unwrap();
        d
    }

    #[test]
    fn arguments_reach_the_running_instance() {
        // By socket where there are any, and by port.
        for long in [false, true] {
            let d = dirs(long);
            assert!(!forward(&d, &[]));
            let (tx, rx) = std::sync::mpsc::channel();
            listen(&d, move |a| tx.send(a).unwrap()).unwrap();
            assert_eq!(d.state.join("instance").exists(), long || cfg!(windows));
            // Others that connect and say nothing are in nobody's way.
            #[cfg(unix)]
            let _silent: Vec<_> = (0..if long { 0 } else { 8 }).map(|_| std::os::unix::net::UnixStream::connect(socket(&d)).unwrap()).collect();
            let port = std::fs::read_to_string(d.state.join("instance")).ok().and_then(|f| f.split(' ').next()?.parse::<u16>().ok());
            let _idle: Vec<_> = port.iter().flat_map(|p| (0..8).map(move |_| TcpStream::connect((Ipv4Addr::LOCALHOST, *p)).unwrap())).collect();
            let t = Instant::now();
            assert!(forward(&d, &["ssh://dev/home".into(), "a b".into()]));
            assert!(t.elapsed() < Duration::from_millis(1500));
            assert_eq!(rx.recv().unwrap(), ["ssh://dev/home", "a b"]);
            if let Some(p) = port {
                std::fs::write(d.state.join("instance"), format!("{p} wrong 2")).unwrap();
                assert!(!forward(&d, &["x".into()]));
                assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
            }
            std::fs::remove_dir_all(d.state.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn whoever_waits_at_an_old_port_learns_nothing() {
        let d = dirs(false);
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        std::fs::write(d.state.join("instance"), format!("{} the-token 2", l.local_addr().unwrap().port())).unwrap();
        let heard = std::thread::spawn(move || {
            let mut c = l.accept().unwrap().0;
            c.write_all(b"0123456789abcdef\nno idea\n").unwrap();
            let mut s = String::new();
            c.read_to_string(&mut s).unwrap();
            s
        });
        assert!(!forward(&d, &["/home/me/private.txt".into()]));
        let heard = heard.join().unwrap();
        assert!(!heard.contains("the-token") && !heard.contains("private"), "{heard}");
        std::fs::remove_dir_all(d.state.parent().unwrap()).unwrap();
    }
}
