//! Terminal sessions: one emulator, fed by a local PTY or an SSH channel.

use crate::machine::{FsError, FsResult, MachineId};
use crate::ssh::SshMachine;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use parking_lot::Mutex;
use portable_pty::{ChildKiller, CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;

pub use alacritty_terminal;

enum Input {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// What waits to be read by the program. One that does not read, or a server
/// that does not answer, must not make this grow without end.
#[derive(Clone)]
struct Queue { tx: UnboundedSender<Input>, waiting: Arc<AtomicUsize> }

/// The most the user can send ahead, in bytes, and the most that the terminal
/// answers by itself.
const MAX_TYPED: usize = 32 << 20;
const MAX_ANSWERS: usize = 64 << 10;

impl Queue {
    fn send(&self, d: Vec<u8>, most: usize) -> bool {
        let n = d.len();
        if self.waiting.try_update(Ordering::AcqRel, Ordering::Acquire, |w| (w + n <= most).then_some(w + n)).is_err() { return false; }
        self.tx.send(Input::Data(d)).is_ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size { pub cols: u16, pub rows: u16 }

impl Dimensions for Size {
    fn total_lines(&self) -> usize { self.rows as usize }
    fn screen_lines(&self) -> usize { self.rows as usize }
    fn columns(&self) -> usize { self.cols as usize }
}

#[derive(Default)]
struct Shared {
    title: Mutex<Option<String>>,
    clipboard: Mutex<Option<String>>,
}

/// Receives events from the emulator while it parses output.
#[derive(Clone)]
pub struct Proxy {
    input: Queue,
    shared: Arc<Shared>,
}

impl EventListener for Proxy {
    fn send_event(&self, e: Event) {
        match e {
            Event::PtyWrite(s) => { self.input.send(s.into_bytes(), MAX_ANSWERS); },
            Event::Title(t) => *self.shared.title.lock() = Some(t),
            Event::ResetTitle => *self.shared.title.lock() = None,
            // Programs may set the clipboard but never read it.
            Event::ClipboardStore(_, s) => *self.shared.clipboard.lock() = Some(s),
            Event::ColorRequest(i, f) => {
                let c = if i == 257 { Rgb { r: 0x1b, g: 0x20, b: 0x28 } } else { Rgb { r: 0xd8, g: 0xde, b: 0xe9 } };
                self.input.send(f(c).into_bytes(), MAX_ANSWERS);
            }
            _ => {}
        }
    }
}

pub struct Terminal {
    pub machine: MachineId,
    pub term: Arc<Mutex<Term<Proxy>>>,
    input: Queue,
    shared: Arc<Shared>,
    exited: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    size: Size,
    /// Ends the local program, whatever still waits to be written to it.
    kill: Option<Box<dyn ChildKiller + Send + Sync>>,
    /// Dropped with the terminal, which closes a remote one at once.
    _open: watch::Sender<()>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

/// Parses output that arrives in arbitrary pieces. The parser drops text that
/// follows a character split between two of them (vte 0.15), so the beginning
/// of such a character waits here for its end.
#[derive(Default)]
struct Feed { parser: Processor, rest: Vec<u8> }

impl Feed {
    fn advance<L: EventListener>(&mut self, term: &Mutex<Term<L>>, data: &[u8]) {
        let joined;
        let data = if self.rest.is_empty() { data } else { self.rest.extend_from_slice(data); joined = std::mem::take(&mut self.rest); &joined };
        let (now, later) = data.split_at(data.len() - unfinished(data));
        self.rest = later.to_vec();
        self.parser.advance(&mut *term.lock(), now);
    }
}

/// The length of an incomplete UTF-8 character at the end of `b`.
fn unfinished(b: &[u8]) -> usize {
    for n in 1..=b.len().min(3) {
        let c = b[b.len() - n];
        let len = match c { 0x80..=0xbf => continue, 0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, _ => 1 };
        return if len > n { n } else { 0 };
    }
    0
}

impl Terminal {
    fn new(machine: MachineId, size: Size, scrollback: usize) -> (Self, UnboundedReceiver<Input>) {
        let (tx, rx) = unbounded_channel();
        let input = Queue { tx, waiting: Arc::default() };
        let shared = Arc::new(Shared::default());
        let config = Config { scrolling_history: scrollback, ..Default::default() };
        let term = Term::new(config, &size, Proxy { input: input.clone(), shared: shared.clone() });
        let t = Self { machine, term: Arc::new(Mutex::new(term)), input, shared, exited: Default::default(), lost: Default::default(), size, kill: None, _open: watch::channel(()).0 };
        (t, rx)
    }

    pub fn local(dir: Option<&str>, shell: &str, size: Size, scrollback: usize, wake: Wake) -> FsResult<Self> {
        let pair = native_pty_system().openpty(pty_size(size)).map_err(FsError::other)?;
        let mut cmd = if shell.is_empty() { CommandBuilder::new_default_prog() } else {
            let mut w = shell.split_whitespace();
            let mut c = CommandBuilder::new(w.next().unwrap_or("sh"));
            c.args(w);
            c
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "Relay");
        if let Some(d) = dir.map(str::to_owned).or_else(|| dirs::home_dir().map(|h| crate::path::from_native(&h))) { cmd.cwd(d); }
        let mut child = pair.slave.spawn_command(cmd).map_err(FsError::other)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(FsError::other)?;
        let mut writer = pair.master.take_writer().map_err(FsError::other)?;
        let (mut t, mut rx) = Self::new(MachineId::local(), size, scrollback);
        t.kill = Some(child.clone_killer());
        let (master, waiting) = (pair.master, t.input.waiting.clone());
        #[cfg(unix)]
        let fd = master.as_raw_fd().ok_or_else(|| FsError::Other("the terminal has no descriptor".into()))?;
        // Then nobody waits for ever for a program that is gone.
        #[cfg(unix)]
        // SAFETY: the descriptor is open; `master` lives in the thread below.
        unsafe { libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK); }
        let (open, ended) = (t._open.subscribe(), t.exited.clone());
        std::thread::spawn(move || {
            while let Some(i) = rx.blocking_recv() {
                match i {
                    Input::Data(d) => {
                        let mut rest = &d[..];
                        while !rest.is_empty() {
                            if open.has_changed().is_err() || ended.load(Ordering::Acquire) { return; }
                            match writer.write(rest) {
                                Ok(n) if n > 0 => rest = &rest[n..],
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                                #[cfg(unix)]
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => wait_for(fd, libc::POLLOUT),
                                _ => return,
                            }
                        }
                        let _ = writer.flush();
                        waiting.fetch_sub(d.len(), Ordering::AcqRel);
                    }
                    Input::Resize { cols, rows } => drop(master.resize(pty_size(Size { cols, rows }))),
                }
            }
        });
        let (term, exited) = (t.term.clone(), t.exited.clone());
        // On Windows the output does not end with the program, only with the terminal.
        #[cfg(windows)]
        { let (exited, wake) = (exited.clone(), wake.clone()); std::thread::spawn(move || { let _ = child.wait(); std::thread::sleep(std::time::Duration::from_millis(200)); exited.store(true, Ordering::Release); wake(); }); }
        // One of its own, as the other is closed with the thread that writes.
        #[cfg(unix)]
        // SAFETY: `fd` stays open at least until the terminal is returned.
        let from = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        std::thread::spawn(move || {
            let mut p = Feed::default();
            let mut buf = vec![0; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => { p.advance(&term, &buf[..n]); wake(); }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    #[cfg(unix)]
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => wait_for(from.as_raw_fd(), libc::POLLIN),
                    _ => break,
                }
            }
            #[cfg(unix)]
            let _ = child.wait();
            exited.store(true, Ordering::Release);
            wake();
        });
        Ok(t)
    }

    /// Must be called within a Tokio runtime.
    pub async fn remote(m: &SshMachine, dir: Option<&str>, tmux: Option<&str>, size: Size, scrollback: usize, wake: Wake) -> FsResult<Self> {
        let ch = m.open_shell(size.cols as u32, size.rows as u32, dir, tmux).await?;
        let (t, mut rx) = Self::new(crate::machine::Machine::id(m).clone(), size, scrollback);
        let (term, exited, lost) = (t.term.clone(), t.exited.clone(), t.lost.clone());
        let (mut read, write) = ch.split();
        let (mut open, waiting) = (t._open.subscribe(), t.input.waiting.clone());
        tokio::spawn(async move {
            let feed = async {
                while let Some(i) = rx.recv().await {
                    let r = match i {
                        Input::Data(d) => { let n = d.len(); let r = write.data_bytes(d).await; waiting.fetch_sub(n, Ordering::AcqRel); r }
                        Input::Resize { cols, rows } => write.window_change(cols as u32, rows as u32, 0, 0).await,
                    };
                    if r.is_err() { break; }
                }
            };
            // Closing does not wait for a server that accepts nothing more.
            tokio::select! { _ = feed => {} _ = async { while open.changed().await.is_ok() {} } => {} }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), write.close()).await;
        });
        tokio::spawn(async move {
            use russh::ChannelMsg::*;
            let mut p = Feed::default();
            loop {
                // The server always closes the channel when the shell ends.
                let Some(m) = read.wait().await else { lost.store(true, Ordering::Release); break };
                match m {
                    Data { data } | ExtendedData { data, .. } => { p.advance(&term, &data); wake(); }
                    Close => break,
                    _ => {}
                }
            }
            exited.store(true, Ordering::Release);
            wake();
        });
        Ok(t)
    }

    /// `false` if so much waits already that this was not taken.
    pub fn write(&self, d: impl Into<Vec<u8>>) -> bool { self.input.send(d.into(), MAX_TYPED) }
    pub fn exited(&self) -> bool { self.exited.load(Ordering::Acquire) }
    /// Ended because the connection dropped, not because the shell finished.
    pub fn lost(&self) -> bool { self.lost.load(Ordering::Acquire) }
    pub fn title(&self) -> Option<String> { self.shared.title.lock().clone() }
    pub fn take_clipboard(&self) -> Option<String> { self.shared.clipboard.lock().take() }
    pub fn resize(&mut self, s: Size) {
        if s != self.size && s.cols > 1 && s.rows > 0 {
            self.size = s;
            self.term.lock().resize(s);
            let _ = self.input.tx.send(Input::Resize { cols: s.cols, rows: s.rows });
        }
    }
    /// Visible text, for tests and accessibility.
    pub fn screen(&self) -> String {
        let t = self.term.lock();
        let mut s = String::new();
        let mut line = None;
        for c in t.grid().display_iter() {
            if line.is_some_and(|l| l != c.point.line) { s.push('\n'); }
            line = Some(c.point.line);
            s.push(c.c);
        }
        s
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let Some(mut k) = self.kill.take().filter(|_| !self.exited()) else { return };
        // It is given a moment to end by itself.
        std::thread::spawn(move || { let _ = k.kill(); });
    }
}

/// Waits until a terminal can be read or written, or a moment.
#[cfg(unix)]
fn wait_for(fd: std::os::fd::RawFd, what: i16) {
    let mut p = libc::pollfd { fd, events: what, revents: 0 };
    // SAFETY: one valid entry.
    unsafe { libc::poll(&mut p, 1, 250); }
    // A closed other side is always "ready", which must not keep the processor busy.
    if p.revents & what == 0 && p.revents != 0 { std::thread::sleep(std::time::Duration::from_millis(20)); }
}

fn pty_size(s: Size) -> PtySize {
    PtySize { rows: s.rows, cols: s.cols, pixel_width: 0, pixel_height: 0 }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn characters_survive_any_split() {
        use alacritty_terminal::event::VoidListener;
        use alacritty_terminal::index::{Column, Line, Point};
        let text = "déjà vu — éé \x1b[1m漢字\x1b[0m 🦀!".as_bytes();
        let shown = |cuts: &[usize]| {
            let t = Mutex::new(Term::new(Config::default(), &Size { cols: 80, rows: 2 }, VoidListener));
            let (mut f, mut from) = (Feed::default(), 0);
            for &c in cuts.iter().chain([&text.len()]) { f.advance(&t, &text[from..c]); from = c; }
            let t = t.lock();
            t.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(0), t.last_column()))
        };
        let whole = shown(&[]);
        assert_eq!(whole.trim_end(), "déjà vu — éé 漢字 🦀!");
        for a in 0..=text.len() { for b in a..=text.len() { assert_eq!(shown(&[a, b]), whole, "split at {a} and {b}"); } }
        // Bytes that are no UTF-8 are passed on.
        assert_eq!([unfinished(b"\xff\xfe"), unfinished(b"a\x80\x80\x80\x80"), unfinished(b"")], [0, 0, 0]);
    }

    #[test]
    fn local_shell_runs_and_exits() {
        let mut t = Terminal::local(Some("/"), "sh", Size { cols: 80, rows: 10 }, 100, Arc::new(|| {})).unwrap();
        t.resize(Size { cols: 100, rows: 12 });
        t.write("echo $((6*7))-$PWD; stty size; exit\n");
        for _ in 0..200 {
            if t.exited() { break; }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let s = t.screen();
        assert!(t.exited() && s.contains("42-/") && s.contains("12 100"), "{s}");
    }

    #[test]
    fn a_program_that_does_not_read_can_be_closed() {
        let d = tempfile::tempdir().unwrap();
        let pid = d.path().join("pid");
        let t = Terminal::local(Some(d.path().to_str().unwrap()), "sh", Size { cols: 80, rows: 10 }, 100, Arc::new(|| {})).unwrap();
        t.write("stty raw -echo; echo $$ > pid.new; mv pid.new pid; exec sleep 600\n");
        let until = |f: &dyn Fn() -> bool| { let t = std::time::Instant::now(); while !f() { assert!(t.elapsed().as_secs() < 10); std::thread::sleep(std::time::Duration::from_millis(10)); } };
        until(&|| pid.exists());
        let pid: i32 = std::fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
        // What it is sent waits, but only up to a limit.
        let mut n = 0;
        while t.write(vec![b'x'; 1 << 20]) { n += 1; assert!(n <= 40); }
        assert!(n >= 30);
        assert!(!t.input.send(b"answer".to_vec(), MAX_ANSWERS), "answers count too");
        let (alive, w) = (Arc::downgrade(&t.input.waiting), Arc::downgrade(&t.term));
        drop(t);
        // SAFETY: asks only whether the process exists.
        until(&|| unsafe { libc::kill(pid, 0) } != 0);
        until(&|| alive.strong_count() == 0 && w.strong_count() == 0);
    }
}
