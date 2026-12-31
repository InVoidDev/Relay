//! One running Relay per user; later invocations hand over their arguments.

use relay_core::persist::{Dirs, write_atomic};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::Duration;

/// Gives `args` to the running instance. False if there is none.
pub fn forward(dirs: &Dirs, args: &[String]) -> bool {
    let Ok(s) = std::fs::read_to_string(dirs.state.join("instance")) else { return false };
    let Some((port, token)) = s.trim().split_once(' ') else { return false };
    let Ok(port) = port.parse::<u16>() else { return false };
    let go = || -> std::io::Result<bool> {
        let mut c = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_millis(500))?;
        c.set_read_timeout(Some(Duration::from_secs(3)))?;
        writeln!(c, "{token}")?;
        writeln!(c, "{}", serde_json::to_string(args)?)?;
        let mut answer = String::new();
        BufReader::new(c).read_line(&mut answer)?;
        Ok(answer.trim() == "ok")
    };
    go().unwrap_or(false)
}

/// Accepts arguments from later invocations.
pub fn listen(dirs: &Dirs, on: impl Fn(Vec<String>) + Send + 'static) -> std::io::Result<()> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    // The token keeps other local users out; the file is readable by us only.
    let token = relay_core::vault::new_id();
    write_atomic(&dirs.state.join("instance"), format!("{} {token}", l.local_addr()?.port()).as_bytes())?;
    std::thread::Builder::new().name("instance".into()).spawn(move || for c in l.incoming().flatten() {
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut lines = BufReader::new((&c).take(1 << 20)).lines();
        if lines.next().and_then(Result::ok).as_deref() != Some(&token) { continue; }
        if let Some(Ok(l)) = lines.next() && let Ok(args) = serde_json::from_str(&l) { on(args); let _ = writeln!(&c, "ok"); }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arguments_reach_the_running_instance() {
        let root = std::env::temp_dir().join(format!("relay-instance-{}", relay_core::vault::new_id()));
        let d = Dirs::at(&root);
        d.create().unwrap();
        assert!(!forward(&d, &[]));
        let (tx, rx) = std::sync::mpsc::channel();
        listen(&d, move |a| tx.send(a).unwrap()).unwrap();
        assert!(forward(&d, &["ssh://dev/home".into(), "a b".into()]));
        assert_eq!(rx.recv().unwrap(), ["ssh://dev/home", "a b"]);
        let f = std::fs::read_to_string(d.state.join("instance")).unwrap();
        std::fs::write(d.state.join("instance"), format!("{} wrong", f.split(' ').next().unwrap())).unwrap();
        assert!(!forward(&d, &["x".into()]));
        std::fs::remove_dir_all(root).unwrap();
    }
}
