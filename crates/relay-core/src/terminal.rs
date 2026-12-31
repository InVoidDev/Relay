//! Terminal sessions: one emulator, fed by a local PTY or an SSH channel.

use crate::machine::{FsError, FsResult, MachineId};
use crate::ssh::SshMachine;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

pub use alacritty_terminal;

pub enum Input {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Close,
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
    input: UnboundedSender<Input>,
    shared: Arc<Shared>,
}

impl EventListener for Proxy {
    fn send_event(&self, e: Event) {
        match e {
            Event::PtyWrite(s) => drop(self.input.send(Input::Data(s.into_bytes()))),
            Event::Title(t) => *self.shared.title.lock() = Some(t),
            Event::ResetTitle => *self.shared.title.lock() = None,
            // Programs may set the clipboard but never read it.
            Event::ClipboardStore(_, s) => *self.shared.clipboard.lock() = Some(s),
            Event::ColorRequest(i, f) => {
                let c = if i == 257 { Rgb { r: 0x1b, g: 0x20, b: 0x28 } } else { Rgb { r: 0xd8, g: 0xde, b: 0xe9 } };
                drop(self.input.send(Input::Data(f(c).into_bytes())));
            }
            _ => {}
        }
    }
}

pub struct Terminal {
    pub machine: MachineId,
    pub term: Arc<Mutex<Term<Proxy>>>,
    input: UnboundedSender<Input>,
    shared: Arc<Shared>,
    exited: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    size: Size,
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
        let (input, rx) = unbounded_channel();
        let shared = Arc::new(Shared::default());
        let config = Config { scrolling_history: scrollback, ..Default::default() };
        let term = Term::new(config, &size, Proxy { input: input.clone(), shared: shared.clone() });
        let t = Self { machine, term: Arc::new(Mutex::new(term)), input, shared, exited: Default::default(), lost: Default::default(), size };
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
        let (t, mut rx) = Self::new(MachineId::local(), size, scrollback);
        let mut killer = child.clone_killer();
        let master = pair.master;
        std::thread::spawn(move || {
            while let Some(i) = rx.blocking_recv() {
                match i {
                    Input::Data(d) => if writer.write_all(&d).and_then(|_| writer.flush()).is_err() { break },
                    Input::Resize { cols, rows } => drop(master.resize(pty_size(Size { cols, rows }))),
                    Input::Close => break,
                }
            }
            let _ = killer.kill();
        });
        let (term, exited) = (t.term.clone(), t.exited.clone());
        std::thread::spawn(move || {
            let mut p = Feed::default();
            let mut buf = vec![0; 64 * 1024];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 { break; }
                p.advance(&term, &buf[..n]);
                wake();
            }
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
        tokio::spawn(async move {
            while let Some(i) = rx.recv().await {
                let r = match i {
                    Input::Data(d) => write.data_bytes(d).await,
                    Input::Resize { cols, rows } => write.window_change(cols as u32, rows as u32, 0, 0).await,
                    Input::Close => break,
                };
                if r.is_err() { break; }
            }
            let _ = write.close().await;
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

    pub fn write(&self, d: impl Into<Vec<u8>>) { let _ = self.input.send(Input::Data(d.into())); }
    pub fn exited(&self) -> bool { self.exited.load(Ordering::Acquire) }
    /// Ended because the connection dropped, not because the shell finished.
    pub fn lost(&self) -> bool { self.lost.load(Ordering::Acquire) }
    pub fn title(&self) -> Option<String> { self.shared.title.lock().clone() }
    pub fn take_clipboard(&self) -> Option<String> { self.shared.clipboard.lock().take() }
    pub fn resize(&mut self, s: Size) {
        if s != self.size && s.cols > 1 && s.rows > 0 {
            self.size = s;
            self.term.lock().resize(s);
            let _ = self.input.send(Input::Resize { cols: s.cols, rows: s.rows });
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
    fn drop(&mut self) { let _ = self.input.send(Input::Close); }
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
}
