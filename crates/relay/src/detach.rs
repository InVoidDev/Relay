//! Starting the window in a process of its own, so that a terminal neither
//! waits for it nor takes it along when it is closed.

use relay_core::persist::Dirs;
use std::process::{Child, Command, Stdio};

/// Relay starts itself with this as the first argument.
pub const WINDOW: &str = "--window";

/// Whether closing a terminal would end this process. Who asks for the log wants to read it there.
#[cfg(unix)]
pub fn in_terminal() -> bool { std::env::var_os("RELAY_LOG").is_none() && std::fs::File::open("/dev/tty").is_ok() }

fn start(open: &[String]) -> anyhow::Result<Child> {
    let program = std::env::current_exe()?;
    let mut c = Command::new(program.canonicalize().unwrap_or(program));
    c.arg(WINDOW).args(open).stdin(Stdio::null()).stdout(Stdio::null()).stderr(if cfg!(unix) { Stdio::piped() } else { Stdio::null() });
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` may be called between fork and exec. It cannot fail in a new process.
        unsafe { c.pre_exec(|| { libc::setsid(); Ok(()) }); }
    }
    Ok(c.spawn()?)
}

/// Opens the window and returns once it is ready. What goes wrong until then is shown here.
#[cfg(unix)]
pub fn window(open: &[String]) -> anyhow::Result<()> {
    let mut c = start(open)?;
    if relay(c.stderr.take().expect("it is piped"), &mut std::io::stderr()) { return Ok(()); }
    let s = c.wait()?;
    if s.success() { return Ok(()); }
    if s.code().is_none() { eprintln!("relay: the window ended unexpectedly ({s})"); }
    std::process::exit(s.code().unwrap_or(1));
}

/// Passes on everything up to the sign of `ready`. False if that never comes.
#[cfg(unix)]
fn relay(mut from: impl std::io::Read, to: &mut impl std::io::Write) -> bool {
    let mut b = [0; 4096];
    loop {
        let n = match from.read(&mut b) { Ok(0) => return false, Ok(n) => n, Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue, Err(_) => return false };
        let end = b[..n].iter().position(|b| *b == 0);
        let _ = to.write_all(&b[..end.unwrap_or(n)]);
        if end.is_some() { return true; }
    }
}

/// Tells the process that waits in `window`, and says nothing to the terminal any more.
#[cfg(unix)]
pub fn ready() {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    let _ = std::io::stderr().write_all(&[0]);
    // Writing where nobody reads any more would be an error.
    if let Ok(n) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        // SAFETY: both are open, and the standard library does not own the second one.
        unsafe { libc::dup2(n.as_raw_fd(), libc::STDERR_FILENO); }
    }
}

/// Opens the window and returns when everything in `open` is closed again.
#[cfg(unix)]
pub fn wait(dirs: &Dirs, open: &[String]) -> anyhow::Result<()> {
    window(&[])?;
    anyhow::ensure!(crate::instance::forward(dirs, open, true), "the window does not answer");
    Ok(())
}
#[cfg(not(unix))]
pub fn wait(dirs: &Dirs, open: &[String]) -> anyhow::Result<()> {
    let mut c = start(&[])?;
    while !crate::instance::forward(dirs, open, true) {
        if let Some(s) = c.try_wait()? && !s.success() { std::process::exit(s.code().unwrap_or(1)); }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn messages_are_passed_on_until_the_window_is_ready() {
        let told = |from: &[u8]| { let mut to = Vec::new(); (super::relay(from, &mut to), to) };
        assert_eq!(told(b"a warning\n\0later"), (true, b"a warning\n".to_vec()));
        assert_eq!(told(b"no display\n"), (false, b"no display\n".to_vec()));
    }
}
