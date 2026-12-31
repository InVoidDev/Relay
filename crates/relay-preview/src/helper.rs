//! The engine in a process of its own.
//!
//! Documents can nest so deeply that the engine runs out of stack, which ends
//! the whole process, or keep it busy without end. Neither may take the editor
//! and unsaved work along. Both sides exchange frames over the standard
//! streams: a length, a tag and the content. PDF documents do the same, each in
//! another process; see `pdf.rs`.

use crate::{Event, Fetch, Msg, Reply, Size, Style, run};
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Without an answer for this long, the engine is stuck.
const PATIENCE: Duration = Duration::from_secs(12);
/// More than any picture of a window needs.
const MAX_FRAME: usize = 300 << 20;

pub(crate) fn write(w: &mut impl Write, tag: u8, parts: &[&[u8]]) -> std::io::Result<()> {
    let n: usize = parts.iter().map(|p| p.len()).sum();
    w.write_all(&(n as u32).to_le_bytes())?;
    w.write_all(&[tag])?;
    for p in parts { w.write_all(p)?; }
    w.flush()
}
/// `most` is the largest frame taken.
pub(crate) fn read(r: &mut impl Read, most: usize) -> Option<(u8, Vec<u8>)> {
    let mut h = [0; 5];
    r.read_exact(&mut h).ok()?;
    let n = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
    if n > most { return None; }
    let mut v = Vec::new();
    (r.take(n as u64).read_to_end(&mut v).ok()? == n).then_some((h[4], v))
}
pub(crate) fn number(b: &[u8]) -> Option<(u64, &[u8])> { let (n, rest) = b.split_at_checked(8)?; Some((u64::from_le_bytes(n.try_into().ok()?), rest)) }
pub(crate) fn floats<const N: usize>(b: &[u8]) -> Option<([f32; N], &[u8])> {
    let (head, rest) = b.split_at_checked(4 * N)?;
    let mut f = [0.0; N];
    for (f, c) in f.iter_mut().zip(head.as_chunks::<4>().0) { *f = f32::from_le_bytes(*c); }
    Some((f, rest))
}
pub(crate) fn bytes(f: &[f32]) -> Vec<u8> { f.iter().flat_map(|f| f.to_le_bytes()).collect() }

fn send(w: &mut impl Write, m: &Msg) -> std::io::Result<()> {
    match m {
        Msg::Load { text, path, style } => {
            let style = style.as_ref().map(|s| serde_json::json!([s.background, s.text, s.muted, s.accent, s.raised, s.border, s.dark]));
            write(w, b'l', &[&serde_json::to_vec(&serde_json::json!([path, style, text]))?])
        }
        Msg::Size(s) => write(w, b's', &[&bytes(&[s.width as f32, s.height as f32, s.scale])]),
        Msg::Scroll(x, y) => write(w, b'p', &[&bytes(&[*x, *y])]),
        Msg::Click(x, y) => write(w, b'c', &[&bytes(&[*x, *y])]),
        Msg::Ping(n) => write(w, b'a', &[&n.to_le_bytes()]),
        Msg::Wake => Ok(()),
    }
}
fn received(tag: u8, b: &[u8]) -> Option<Msg> {
    Some(match tag {
        b'l' => {
            let v: serde_json::Value = serde_json::from_slice(b).ok()?;
            let s = |v: &serde_json::Value| v.as_str().map(String::from);
            let style = &v[1];
            let style = if style.is_null() { None } else { Some(Style { background: s(&style[0])?, text: s(&style[1])?, muted: s(&style[2])?, accent: s(&style[3])?, raised: s(&style[4])?, border: s(&style[5])?, dark: style[6].as_bool()? }) };
            Msg::Load { path: s(&v[0])?, style, text: s(&v[2])? }
        }
        b's' => { let ([w, h, scale], _) = floats(b)?; Msg::Size(Size { width: w as u32, height: h as u32, scale }) }
        b'p' => { let ([x, y], _) = floats(b)?; Msg::Scroll(x, y) }
        b'c' => { let ([x, y], _) = floats(b)?; Msg::Click(x, y) }
        b'a' => Msg::Ping(number(b)?.0),
        _ => return None,
    })
}

/// The engine's side. Returns when the other one is gone.
pub fn serve() {
    limit();
    let out = Arc::new(Mutex::new(BufWriter::new(std::io::stdout())));
    let waiting = Arc::new(Mutex::new(HashMap::<u64, Reply>::new()));
    let (tx, rx) = mpsc::channel();
    let (o, w, next) = (out.clone(), waiting.clone(), AtomicU64::new(0));
    let fetch: Fetch = Arc::new(move |path, reply| {
        let n = next.fetch_add(1, Ordering::Relaxed);
        w.lock().unwrap().insert(n, reply);
        let _ = write(&mut *o.lock().unwrap(), b'R', &[&n.to_le_bytes(), path.as_bytes()]);
    });
    let (o, p, wake) = (out.clone(), out, tx.clone());
    let emit = move |e| {
        let o = &mut *o.lock().unwrap();
        let _ = match e {
            Event::Frame { width, height, rgba, scroll, content } => write(o, b'F', &[&bytes(&[width as f32, height as f32, scroll.0, scroll.1, content.0, content.1]), &rgba]),
            Event::Link(s) => write(o, b'L', &[s.as_bytes()]),
            Event::Failed(s) => write(o, b'E', &[s.as_bytes()]),
        };
    };
    let done = move |n: u64| { let _ = write(&mut *p.lock().unwrap(), b'A', &[&n.to_le_bytes()]); };
    std::thread::Builder::new().name("engine".into()).stack_size(16 << 20).spawn(move || run(rx, wake, fetch, emit, done)).expect("cannot start a thread");
    let mut input = BufReader::new(std::io::stdin());
    while let Some((tag, b)) = read(&mut input, MAX_FRAME) {
        if tag == b'f' {
            let Some((n, b)) = number(&b) else { return };
            let reply = waiting.lock().unwrap().remove(&n);
            if let Some(r) = reply { r((b.first() == Some(&1)).then(|| b[1..].to_vec())); }
        } else if let Some(m) = received(tag, &b) { let _ = tx.send(m); }
    }
}

/// Bounds the memory a document can use, and leaves no copies of it behind
/// should the process fail.
pub(crate) fn limit() {
    #[cfg(unix)]
    {
    let set = |what, n| unsafe { libc::setrlimit(what, &libc::rlimit { rlim_cur: n, rlim_max: n }); };
    set(libc::RLIMIT_CORE, 0);
    #[cfg(target_os = "linux")]
    set(libc::RLIMIT_AS, MEMORY as u64);
    }
    #[cfg(windows)]
    // SAFETY: plain calls with a structure of the size that is given.
    unsafe {
        use windows_sys::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        let mut l: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        l.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        l.BasicLimitInformation.ActiveProcessLimit = 1;
        l.ProcessMemoryLimit = MEMORY;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const l).cast(), size_of_val(&l) as u32);
        AssignProcessToJobObject(job, GetCurrentProcess());
    }
}
#[cfg(target_pointer_width = "64")]
const MEMORY: usize = 4 << 30;

/// Where the system sets no limit to its memory, whether a process uses too much.
#[cfg(target_os = "macos")]
fn swollen(pid: u32) -> bool {
    // SAFETY: the structure has the size that is given.
    unsafe {
        let mut i: libc::proc_taskinfo = std::mem::zeroed();
        let n = size_of::<libc::proc_taskinfo>() as i32;
        libc::proc_pidinfo(pid as i32, libc::PROC_PIDTASKINFO, 0, (&raw mut i).cast(), n) == n && i.pti_resident_size > MEMORY as u64
    }
}
#[cfg(not(target_os = "macos"))]
fn swollen(_: u32) -> bool { false }

/// A process of the engine. Dropping it ends the process.
pub(crate) struct Engine(Child);
impl Engine {
    /// Starts it, with its standard input and output.
    pub(crate) fn start(program: &std::path::Path, args: &[String]) -> std::io::Result<(Self, ChildStdin, std::process::ChildStdout)> {
        let mut c = Command::new(program);
        c.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        // No console window.
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
        let mut child = c.spawn()?;
        let (i, o) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Ok((Self(child), i, o))
    }
    pub(crate) fn swollen(&self) -> bool { swollen(self.0.id()) }
}
impl Drop for Engine { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }

pub struct Host { program: PathBuf, args: Vec<String>, fetch: Fetch, emit: Arc<dyn Fn(Event) + Send + Sync> }

struct Running { child: Engine, input: Arc<Mutex<BufWriter<ChildStdin>>>, answered: Arc<AtomicU64>, asked: u64, since: Instant }

impl Host {
    pub fn new(program: PathBuf, args: Vec<String>, fetch: Fetch, emit: Arc<dyn Fn(Event) + Send + Sync>) -> Self { Self { program, args, fetch, emit } }

    pub(crate) fn run(self, rx: mpsc::Receiver<Msg>) {
        let (gone, ended) = mpsc::channel::<u64>();
        let mut now: Option<(u64, Running)> = None;
        let (mut count, mut size, mut scroll) = (0, None, None);
        loop {
            let first = match rx.recv_timeout(Duration::from_millis(if now.as_ref().is_some_and(|n| n.1.waits()) { 100 } else { 1000 })) {
                Ok(m) => Some(m),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            for n in ended.try_iter() {
                if now.as_ref().is_some_and(|x| x.0 == n) { now = None; (self.emit)(Event::Failed("This document is too complex to be displayed.".into())); }
            }
            if now.as_ref().is_some_and(|(_, r)| r.waits() && r.since.elapsed() > PATIENCE) { now = None; (self.emit)(Event::Failed("Displaying this document took too long.".into())); }
            if now.as_ref().is_some_and(|(_, r)| r.waits() && r.child.swollen()) { now = None; (self.emit)(Event::Failed("This document is too complex to be displayed.".into())); }
            let Some(first) = first else { continue };
            // As in the engine itself: of queued loads only the newest counts.
            let mut all: Vec<Msg> = std::iter::once(first).chain(rx.try_iter()).collect();
            let last = all.iter().rposition(|m| matches!(m, Msg::Load { .. }));
            let mut i = 0;
            all.retain(|m| { i += 1; !matches!(m, Msg::Load { .. }) || Some(i - 1) == last });
            for m in &all { match m { Msg::Size(s) => size = Some(*s), Msg::Scroll(x, y) => scroll = Some((*x, *y)), _ => {} } }
            // After a failure, only another version of the document is tried.
            if now.is_none() && last.is_some() {
                count += 1;
                match self.start(count, gone.clone()) {
                    Ok(r) => now = Some((count, r)),
                    Err(e) => { log::warn!("cannot start the preview engine: {e}"); (self.emit)(Event::Failed("The preview could not be started.".into())); }
                }
                if let Some(s) = size { all.insert(0, Msg::Size(s)); }
                if let Some((x, y)) = scroll { all.push(Msg::Scroll(x, y)); }
            }
            let Some((_, r)) = &mut now else { continue };
            if !r.waits() { r.since = Instant::now(); }
            r.asked += 1;
            all.push(Msg::Ping(r.asked));
            // A failure to write shows as the end of the process.
            let w = &mut *r.input.lock().unwrap();
            for m in &all { if send(w, m).is_err() { break; } }
        }
    }

    fn start(&self, n: u64, gone: mpsc::Sender<u64>) -> std::io::Result<Running> {
        let (child, input, out) = Engine::start(&self.program, &self.args)?;
        let input = Arc::new(Mutex::new(BufWriter::new(input)));
        let mut out = BufReader::new(out);
        let answered = Arc::<AtomicU64>::default();
        let r = Running { child, input: input.clone(), answered: answered.clone(), asked: 0, since: Instant::now() };
        let (fetch, emit) = (self.fetch.clone(), self.emit.clone());
        std::thread::Builder::new().name("preview reader".into()).spawn(move || {
            while let Some((tag, b)) = read(&mut out, MAX_FRAME) {
                let understood = (|| {
                    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                    match tag {
                        b'F' => {
                            let ([w, h, x, y, cw, ch], rgba) = floats(&b)?;
                            let (width, height) = (w as u32, h as u32);
                            if rgba.len() as u64 != width as u64 * height as u64 * 4 { return None; }
                            emit(Event::Frame { width, height, rgba: rgba.to_vec(), scroll: (x, y), content: (cw, ch) });
                        }
                        b'L' => emit(Event::Link(text(&b))),
                        b'E' => emit(Event::Failed(text(&b))),
                        b'A' => answered.store(number(&b)?.0, Ordering::Relaxed),
                        b'R' => {
                            let (n, path) = number(&b)?;
                            let input = input.clone();
                            fetch(text(path), Box::new(move |b| {
                                let _ = write(&mut *input.lock().unwrap(), b'f', &[&n.to_le_bytes(), &[b.is_some() as u8], b.as_deref().unwrap_or(&[])]);
                            }));
                        }
                        _ => return None,
                    }
                    Some(())
                })();
                if understood.is_none() { break; }
            }
            let _ = gone.send(n);
        })?;
        Ok(r)
    }
}

impl Running { fn waits(&self) -> bool { self.answered.load(Ordering::Relaxed) < self.asked } }
