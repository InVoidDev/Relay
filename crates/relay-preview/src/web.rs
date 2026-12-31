//! Interactive web pages, run by an installed Chromium-family browser.
//!
//! Each page has a browser process of its own without a window, spoken to over
//! a private pipe. The page is untrusted, and several layers keep it apart:
//!
//! - The browser's own sandbox stays on. Its profile is a new private folder,
//!   and it does not inherit the environment (no agent sockets, no tokens).
//! - The page lives at an address that does not exist. `serve` answers every
//!   request, and only through the `Fetch` callback; all others are refused.
//! - What does not pass there (sockets, WebRTC, name lookups) meets a proxy
//!   that cannot be reached and, on Linux, a network namespace without network.
//! - Downloads, pop-ups, permissions and other addresses are refused. Links
//!   that lead out are reported, and only after something the user did.

use crate::{Fetch, Size, percent_decode, percent_encode};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://preview.invalid";
/// Edits are shown once typing pauses, or at the latest after `LATEST`.
const PAUSE: Duration = Duration::from_millis(250);
const LATEST: Duration = Duration::from_millis(1500);
/// A page that does not answer for so long is ended.
const HANG: Duration = Duration::from_secs(8);
/// How long a browser may take to say its first word.
const START: Duration = Duration::from_secs(20);
/// A page nobody has seen for so long gives its memory back. It starts again
/// once it is looked at.
const REST: Duration = Duration::from_secs(600);
/// How long after a change of its size a page is expected to look as it should.
const SETTLE: Duration = Duration::from_millis(150);
/// What a page may store, in bytes.
const QUOTA: u64 = 50 << 20;

/// Modifier keys, as the protocol counts them.
pub const ALT: u8 = 1;
pub const CTRL: u8 = 2;
pub const META: u8 = 4;
pub const SHIFT: u8 = 8;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Button { Left, Middle, Right }
impl Button {
    fn name(self) -> &'static str { match self { Self::Left => "left", Self::Middle => "middle", Self::Right => "right" } }
    fn bit(self) -> u8 { match self { Self::Left => 1, Self::Right => 2, Self::Middle => 4 } }
}

/// Positions are in CSS pixels.
#[derive(Clone, PartialEq, Debug)]
pub enum Input {
    Move { x: f32, y: f32, mods: u8 },
    Button { x: f32, y: f32, button: Button, down: bool, mods: u8 },
    Wheel { x: f32, y: f32, dx: f32, dy: f32, mods: u8 },
    /// `text` is what the key types, if anything.
    Key { down: bool, repeat: bool, key: String, code: String, number: u32, text: Option<String>, mods: u8 },
    /// Text without a key: pasted or composed.
    Text(String),
    SelectAll, Undo, Redo,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ask { Alert, Confirm, Prompt }

#[derive(Clone, PartialEq, Debug)]
pub struct Choice { pub label: String, pub enabled: bool }

#[derive(Debug)]
pub enum Event {
    /// The visible part in physical pixels.
    Frame { width: u32, height: u32, rgba: Vec<u8> },
    /// The page now shown, relative to the root; `None` for the document itself.
    Place(Option<String>),
    /// A link that leads out of the preview was followed.
    Link(String),
    /// `alert` and its relatives. The page waits for `answer`.
    Ask { kind: Ask, text: String, value: String },
    /// A drop-down list was opened. `rect` is x, y, width and height.
    Choose { rect: [f32; 4], options: Vec<Choice>, selected: usize },
    /// The CSS name of the mouse pointer.
    Cursor(String),
    /// Text to put on the clipboard, as asked for with `copy`.
    Copied(String),
    /// Other servers the page asked for in vain.
    Blocked(Vec<String>),
    /// The page ended; it starts again with the next load.
    Failed(String),
    /// No usable browser is installed.
    Missing,
}

enum Msg {
    Load { html: String, root: String, path: String }, Restart, Home, Size(Size), Visible(bool), Input(Input), Copy { cut: bool }, Rest,
    Answer(Option<String>), Choose(Option<usize>), End(Option<mpsc::Sender<()>>),
    /// From the browser with this serial number.
    Browser(u64, Value), Gone(u64),
    Served { serial: u64, session: String, request: String, path: String, data: Option<Vec<u8>> },
}

/// A running page. Dropping it ends its browser.
pub struct Page { tx: mpsc::Sender<Msg> }

impl Page {
    /// `browser` names the program to use; empty to look for one.
    pub fn new(browser: String, fetch: Fetch, emit: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let state = State {
            tx: tx.clone(), fetch, emit: Box::new(emit), programs: find(&browser), chrome: None, serial: 0, html: String::new(), root: String::new(), path: String::new(),
            size: None, visible: true, hidden: None, resting: false, session: None, frame: String::new(), context: None, due: None, since: None, place: None, blocked: BTreeSet::new(),
            asking: false, asked: 0, gesture: false, setup: HashSet::new(), ping: None, again: None, typed: None, copy: None, last_ping: Instant::now(), clicks: (0, None, 0.0, 0.0), held: 0, started: Instant::now(), spoke: false, wanted: false, copies: HashSet::new(), loading: None, refused: 0, lost: 0, frames: HashSet::new(), picking: None, settle: None,
        };
        std::thread::Builder::new().name("web preview".into()).spawn(move || state.run(rx)).expect("cannot start a thread");
        Self { tx }
    }
    fn send(&self, m: Msg) { let _ = self.tx.send(m); }
    /// Shows a document at `path`; everything it asks for is looked up below `root`.
    pub fn load(&self, html: String, root: &str, path: &str) { self.send(Msg::Load { html, root: root.into(), path: path.into() }); }
    /// Starts over, also after a failure.
    pub fn restart(&self) { self.send(Msg::Restart); }
    /// Returns to the document from a page it led to.
    pub fn home(&self) { self.send(Msg::Home); }
    pub fn resize(&self, s: Size) { self.send(Msg::Size(s)); }
    /// Hidden pages stand still.
    pub fn show(&self, on: bool) { self.send(Msg::Visible(on)); }
    /// Ends the browser of a hidden page, until the page is shown again.
    pub fn rest(&self) { self.send(Msg::Rest); }
    pub fn input(&self, i: Input) { self.send(Msg::Input(i)); }
    pub fn copy(&self, cut: bool) { self.send(Msg::Copy { cut }); }
    /// Closes the list of `Event::Choose`, with or without a choice.
    pub fn choose(&self, i: Option<usize>) { self.send(Msg::Choose(i)); }
    /// Answers `Event::Ask`; `None` cancels.
    pub fn answer(&self) -> impl FnOnce(Option<String>) + Send + 'static { let tx = self.tx.clone(); move |a| { let _ = tx.send(Msg::Answer(a)); } }
    /// Ends the browser and waits a moment until its files are gone.
    pub fn end(&self) { let (tx, rx) = mpsc::channel(); self.send(Msg::End(Some(tx))); let _ = rx.recv_timeout(Duration::from_secs(2)); }
}
impl Drop for Page { fn drop(&mut self) { self.send(Msg::End(None)); } }

/// Programs that can show pages, best first. Never from the working folder.
pub fn find(chosen: &str) -> Vec<PathBuf> {
    if !chosen.trim().is_empty() { let p = PathBuf::from(chosen.trim()); return if p.is_absolute() && p.is_file() { vec![p] } else { vec![] }; }
    let mut v: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            let Some(d) = std::env::var_os(var).map(PathBuf::from).filter(|d| d.is_absolute()) else { continue };
            for p in ["Microsoft/Edge/Application/msedge.exe", "Google/Chrome/Application/chrome.exe", "Chromium/Application/chrome.exe", "BraveSoftware/Brave-Browser/Application/brave.exe"] { v.push(d.join(p)); }
        }
    } else if cfg!(target_os = "macos") {
        let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"));
        for d in [Some(PathBuf::from("/Applications")), home].into_iter().flatten() {
            for n in ["Google Chrome", "Chromium", "Microsoft Edge", "Brave Browser", "Helium", "Vivaldi"] { v.push(d.join(format!("{n}.app/Contents/MacOS/{n}"))); }
        }
    } else {
        let dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).collect()).unwrap_or_default();
        for n in ["chromium", "chromium-browser", "google-chrome-stable", "google-chrome", "helium-browser", "helium", "brave-browser", "brave", "microsoft-edge-stable", "microsoft-edge", "vivaldi-stable", "vivaldi"] {
            v.extend(dirs.iter().map(|d| d.join(n)).find(|p| p.is_file()));
        }
    }
    v.retain(|p| p.is_file());
    v
}

/// `_lock` tells other instances that the profile is in use.
struct Chrome { child: Child, input: Option<Box<dyn Write + Send>>, _lock: std::fs::File, profile: Option<tempfile::TempDir>, next: u64, scale: f32, stuck: bool }

impl Chrome {
    fn start(program: &Path, scale: f32, serial: u64, tx: &mpsc::Sender<Msg>) -> std::io::Result<Self> {
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| sweep(&std::env::temp_dir()));
        let mut b = tempfile::Builder::new();
        #[cfg(unix)]
        b.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let profile = b.prefix("relay-web-").tempdir()?;
        let dir = profile.path();
        let lock = std::fs::File::create(dir.join(LOCK))?;
        lock.lock()?;
        let mut args: Vec<String> = [
            "--headless=new", "--no-first-run", "--no-default-browser-check", "--disable-extensions", "--disable-component-extensions-with-background-pages",
            "--disable-background-networking", "--disable-component-update", "--disable-sync", "--disable-default-apps", "--disable-domain-reliability", "--disable-breakpad",
            "--disable-crash-reporter", "--no-pings", "--password-store=basic", "--use-mock-keychain", "--mute-audio", "--block-new-web-contents", "--deny-permission-prompts",
            // Port 0 can never be connected to.
            "--proxy-server=http://127.0.0.1:0", "--proxy-bypass-list=<-loopback>", "--host-resolver-rules=MAP * ~NOTFOUND",
            // All frames come from the same folder. In one process, `WITHOUT` reaches them in time.
            "--disable-features=IsolateSandboxedIframes",
            // The switch had another name in earlier versions.
            "--webrtc-ip-handling-policy=disable_non_proxied_udp", "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        ].map(String::from).into();
        args.push(format!("--force-device-scale-factor={scale}"));
        args.push(format!("--user-data-dir={}", dir.display()));
        let (mut c, pipes) = command(program, args, dir)?;
        c.env_clear().stderr(Stdio::null()).current_dir(dir);
        for k in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "LD_LIBRARY_PATH", "SystemRoot", "SystemDrive", "windir", "ComSpec", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "ProgramW6432", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE"] {
            if let Some(v) = std::env::var_os(k) { c.env(k, v); }
        }
        for k in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TMPDIR", "TEMP", "TMP", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_RUNTIME_DIR"] { c.env(k, dir); }
        // Without them the browser takes any profile for the user's own, and refuses to be controlled.
        if cfg!(windows) { for n in ["Local", "Roaming"] { std::fs::create_dir_all(dir.join("AppData").join(n))?; } }
        // For the user's fonts.
        if cfg!(target_os = "linux") && let Some(d) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share"))) { c.env("XDG_DATA_HOME", d); }
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; c.creation_flags(0x0800_0000); }
        let mut child = c.spawn()?;
        let (input, output) = pipes.open(&mut child);
        let tx = tx.clone();
        std::thread::Builder::new().name("web preview pipe".into()).spawn(move || {
            let mut r = BufReader::with_capacity(1 << 16, output);
            loop {
                let mut b = Vec::new();
                match r.read_until(0, &mut b) { Ok(n) if n > 0 => {} _ => break }
                b.pop();
                if let Ok(v) = serde_json::from_slice(&b) && tx.send(Msg::Browser(serial, v)).is_err() { return; }
            }
            let _ = tx.send(Msg::Gone(serial));
        })?;
        Ok(Self { child, input: Some(input), _lock: lock, profile: Some(profile), next: 0, stuck: false, scale })
    }
    fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> u64 {
        self.next += 1;
        let mut m = json!({ "id": self.next, "method": method, "params": params });
        if let Some(s) = session { m["sessionId"] = s.into(); }
        let mut b = serde_json::to_vec(&m).unwrap_or_default();
        b.push(0);
        // A closed pipe is noticed by its reader.
        if let Some(i) = &mut self.input { let _ = i.write_all(&b).and_then(|_| i.flush()); }
        self.next
    }
}

const LOCK: &str = "relay.lock";

/// Removes profiles that a crash of Relay or the computer has left behind.
fn sweep(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !e.file_name().to_string_lossy().starts_with("relay-web-") || !e.file_type().is_ok_and(|t| t.is_dir()) { continue; }
        // Those in use are locked; others' cannot be opened.
        let Ok(f) = std::fs::File::options().write(true).open(e.path().join(LOCK)) else { continue };
        if f.try_lock().is_err() { continue; }
        drop(f);
        let _ = std::fs::remove_dir_all(e.path());
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        // One with a page that is stuck would not close, but crash after a while.
        if !self.stuck { self.send(None, "Browser.close", json!({})); }
        let end = Instant::now() + Duration::from_secs(if self.stuck { 0 } else { 3 });
        // It also ends when its pipe does.
        if !self.stuck { self.input = None; }
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < end { std::thread::sleep(Duration::from_millis(15)); }
        #[cfg(unix)]
        if matches!(self.child.try_wait(), Ok(None)) { let _ = Command::new("/bin/kill").args(["-9", "--", &format!("-{}", self.child.id())]).stderr(Stdio::null()).status(); }
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Its helpers may still write for an instant.
        if let Some(p) = self.profile.take() {
            let p = p.keep();
            // An open file could not be removed on every system.
            let _ = self._lock.unlock();
            for _ in 0..20 { if std::fs::remove_dir_all(&p).is_ok() || !p.exists() { return; } std::thread::sleep(Duration::from_millis(50)); }
            log::warn!("cannot remove {}", p.display());
        }
    }
}

type Ends = (Box<dyn Write + Send>, Box<dyn Read + Send>);

#[cfg(unix)]
struct Pipes;
#[cfg(unix)]
impl Pipes { fn open(self, c: &mut Child) -> Ends { (Box::new(c.stdin.take().unwrap()), Box::new(c.stdout.take().unwrap())) } }

/// The browser talks through its file descriptors 3 and 4, which the shell
/// makes of the usual ones without any further code between fork and exec. It
/// also removes the profile, even if this program is no longer there to do so:
/// the browser ends when its pipe does.
#[cfg(unix)]
fn command(program: &Path, args: Vec<String>, profile: &Path) -> std::io::Result<(Command, Pipes)> {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(if cfg!(target_os = "linux") && no_network().is_some() { no_network().unwrap() } else { Path::new("/bin/sh") });
    if cfg!(target_os = "linux") && no_network().is_some() { c.args(["--user", "--map-current-user", "--net", "--", "/bin/sh"]); }
    c.args(["-c", "exec 3<&0 4>&1 </dev/null >/dev/null; d=$1; shift; \"$@\"; rm -rf -- \"$d\"", "relay-preview"]).arg(profile).arg(program).arg("--remote-debugging-pipe").args(args).arg("about:blank");
    // A group of its own can be ended as a whole, and Ctrl+C in a terminal passes it by.
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).process_group(0);
    Ok((c, Pipes))
}

/// `unshare`, if this system lets users make a network namespace of their own.
#[cfg(unix)]
fn no_network() -> Option<&'static Path> {
    static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| {
        let p = ["/usr/bin/unshare", "/bin/unshare"].into_iter().map(PathBuf::from).find(|p| p.is_file())?;
        let ok = Command::new(&p).args(["--user", "--map-current-user", "--net", "--", "/bin/sh", "-c", ":"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        ok.then_some(p)
    }).as_deref()
}

#[cfg(windows)]
struct Pipes { ours: Ends, _theirs: (std::io::PipeReader, std::io::PipeWriter) }
#[cfg(windows)]
impl Pipes { fn open(self, _: &mut Child) -> Ends { self.ours } }

#[cfg(windows)]
fn command(program: &Path, args: Vec<String>, _: &Path) -> std::io::Result<(Command, Pipes)> {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "kernel32")]
    unsafe extern "system" { fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32; }
    let ((from, to), (back, there)) = (std::io::pipe()?, std::io::pipe()?);
    for h in [from.as_raw_handle(), there.as_raw_handle()] {
        // SAFETY: both handles are open for as long as `from` and `there` live.
        if unsafe { SetHandleInformation(h.cast(), 1, 1) } == 0 { return Err(std::io::Error::last_os_error()); }
    }
    let mut c = Command::new(program);
    c.arg("--remote-debugging-pipe").arg(format!("--remote-debugging-io-pipes={},{}", from.as_raw_handle() as usize, there.as_raw_handle() as usize)).args(args).arg("about:blank");
    c.stdin(Stdio::null()).stdout(Stdio::null());
    Ok((c, Pipes { ours: (Box::new(to), Box::new(back)), _theirs: (from, there) }))
}

/// Runs in every frame, apart from the page's own scripts. Reports the pointer's
/// shape and opens lists, which a browser without a window cannot show. Only
/// what the user does counts, not what a script pretends.
const HELPER: &str = r#"(() => {
  let last = '', chosen = null;
  const send = o => relay(JSON.stringify(o));
  addEventListener('mousemove', e => {
    if (!e.isTrusted) return;
    const t = e.composedPath()[0];
    let c = t instanceof Element ? getComputedStyle(t).cursor : 'default';
    if (c === 'auto') c = t instanceof HTMLTextAreaElement || t instanceof HTMLInputElement && !/^(button|submit|reset|checkbox|radio|range|color|file|image)$/.test(t.type) ? 'text' : 'default';
    if (c !== last) send({ cursor: (last = c).slice(0, 40) });
  }, { capture: true, passive: true });
  const open = s => {
    let r = s.getBoundingClientRect(), x = r.x, y = r.y;
    for (let w = window; w !== top; w = w.parent) { let f; try { f = w.frameElement; } catch { return false; } if (!f) return false; const b = f.getBoundingClientRect(); x += b.x + f.clientLeft; y += b.y + f.clientTop; }
    chosen = s; s.focus();
    send({ options: [...s.options].slice(0, 2000).map(o => [o.label.slice(0, 200), !o.disabled && !(o.parentElement instanceof HTMLOptGroupElement && o.parentElement.disabled)]), selected: s.selectedIndex, rect: [x, y, r.width, r.height] });
    return true;
  };
  addEventListener('mousedown', e => {
    if (!e.isTrusted || e.button) return;
    const s = e.composedPath().find(n => n instanceof HTMLSelectElement);
    if (s && !s.multiple && s.size < 2 && !s.disabled && open(s)) e.preventDefault();
  }, true);
  globalThis.relayChoose = i => {
    const s = chosen; chosen = null;
    if (!s || i === s.selectedIndex || !s.options[i] || s.options[i].disabled) return;
    s.selectedIndex = i;
    s.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    s.dispatchEvent(new Event('change', { bubbles: true }));
  };
  globalThis.relayCopy = cut => {
    const e = document.activeElement;
    let s = '';
    if ((e instanceof HTMLInputElement || e instanceof HTMLTextAreaElement) && e.type !== 'password') { try { s = e.value.slice(e.selectionStart, e.selectionEnd); } catch {} }
    s = s || String(getSelection());
    if (cut && s) document.execCommand('delete');
    return s;
  };
})()"#;

/// Ways to talk to the outside that a page has no use for here.
const WITHOUT: &str = "for (const k of ['RTCPeerConnection', 'webkitRTCPeerConnection', 'RTCDataChannel', 'WebTransport']) delete globalThis[k];";

struct State {
    tx: mpsc::Sender<Msg>, fetch: Fetch, emit: Box<dyn Fn(Event) + Send>,
    programs: Vec<PathBuf>, chrome: Option<Chrome>, serial: u64,
    html: String, root: String, path: String,
    size: Option<Size>, visible: bool,
    /// Since when nobody sees it, and whether it has no browser because of that.
    hidden: Option<Instant>, resting: bool,
    /// The page itself: its session, its main frame and the helper's context.
    session: Option<String>, frame: String, context: Option<i64>,
    /// What the page was told first and has not confirmed. Nothing is loaded before
    /// that: loading may change its process, and what the old one was told is lost.
    setup: HashSet<u64>,
    /// When to load again, and since when that has been waiting.
    due: Option<Instant>, since: Option<Instant>,
    place: Option<String>, blocked: BTreeSet<String>,
    asking: bool, asked: u32,
    /// The user did something that may lead to another page.
    gesture: bool,
    /// An unanswered question whether the page is alive, and a second one, as an answer may get lost.
    ping: Option<(u64, Instant)>, again: Option<u64>, last_ping: Instant,
    /// The last key sent and not handled yet, and a copy that waits for it.
    typed: Option<u64>, copy: Option<bool>,
    /// Count, time and place of the last clicks, and the buttons held.
    clicks: (u32, Option<Instant>, f32, f32), held: u8,
    started: Instant, spoke: bool,
    /// Something was loaded and should be running.
    wanted: bool,
    copies: HashSet<u64>,
    /// The number of the last request to load again.
    loading: Option<u64>,
    /// How often in a row that was refused, and how often the page got lost.
    refused: u32, lost: u32,
    /// Sessions of the page and its frames, unlike those of the browser's own parts.
    frames: HashSet<String>,
    /// Session and context of an open list.
    picking: Option<(String, i64)>,
    /// When to ask for a picture once more, and how often at most: the browser drops
    /// the one it is making when the size changes.
    settle: Option<(Instant, u8)>,
}

impl State {
    fn run(mut self, rx: mpsc::Receiver<Msg>) {
        loop {
            let now = Instant::now();
            let wait = if self.chrome.is_none() { Duration::from_secs(3600) } else { [self.due, self.settle.map(|s| s.0)].into_iter().flatten().map(|d| d.saturating_duration_since(now)).min().unwrap_or(Duration::MAX).min(Duration::from_secs(1)) };
            match rx.recv_timeout(wait) {
                Ok(Msg::End(done)) => { self.stop(); if let Some(d) = done { let _ = d.send(()); } return; }
                Ok(m) => self.on(m),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    fn on(&mut self, m: Msg) {
        match m {
            Msg::Load { html, root, path } => {
                let same = root == self.root && path == self.path;
                (self.html, self.root, self.path, self.wanted, self.lost) = (html, root, path, true, 0);
                if self.resting { return; }
                if self.chrome.is_none() { return self.start(); }
                if !self.setup.is_empty() { return; }
                if same && self.session.is_some() { let n = Instant::now(); let s = *self.since.get_or_insert(n); self.due = Some((n + PAUSE).min(s + LATEST)); } else { self.navigate(); }
            }
            Msg::Restart => { self.stop(); self.wanted = true; self.start(); }
            Msg::Home => self.navigate(),
            Msg::Size(s) => {
                let s = Size { width: s.width.clamp(1, 8192), height: s.height.clamp(1, 8192), scale: s.scale.clamp(0.5, 8.0) };
                self.size = Some(s);
                match &self.chrome {
                    None if self.wanted && self.serial == 0 => self.start(),
                    None if self.resting => {}
                    Some(c) if c.scale != s.scale => { self.stop(); self.start(); }
                    _ => self.metrics(),
                }
            }
            Msg::Visible(on) => if on != self.visible {
                (self.visible, self.hidden) = (on, (!on).then(Instant::now));
                if on && std::mem::take(&mut self.resting) && self.wanted { return self.start(); }
                if !on && self.asking { self.asking = false; self.page("Page.handleJavaScriptDialog", json!({ "accept": false })); }
                self.watch();
            }
            Msg::Rest => if !self.visible && self.chrome.is_some() { self.stop(); self.resting = true; },
            Msg::Input(i) => self.input(i),
            // Keys pressed before must have had their effect.
            Msg::Copy { cut } if self.typed.is_some() => self.copy = Some(cut),
            Msg::Copy { cut } => if let Some(c) = self.context && let Some(id) = self.page("Runtime.evaluate", json!({ "expression": format!("relayCopy({cut})"), "contextId": c, "returnByValue": true })) { self.copies.insert(id); },
            Msg::Answer(a) => if std::mem::take(&mut self.asking) {
                self.ping = None;
                self.page("Page.handleJavaScriptDialog", json!({ "accept": a.is_some(), "promptText": a.unwrap_or_default() }));
            },
            Msg::Choose(i) => if let Some((s, c)) = self.picking.take() && let Some(i) = i && let Some(ch) = &mut self.chrome {
                ch.send(Some(&s), "Runtime.evaluate", json!({ "expression": format!("relayChoose({i})"), "contextId": c }));
            },
            Msg::Browser(n, v) if n == self.serial => { self.spoke = true; self.message(v); }
            Msg::Gone(n) if n == self.serial && self.chrome.is_some() => {
                let spoke = self.spoke;
                self.stop();
                if spoke { (self.emit)(Event::Failed("The page has ended unexpectedly.".into())); } else { self.next_program(); }
            }
            Msg::Served { serial, session, request, path, data } if serial == self.serial => self.reply(&session, &request, &path, data),
            _ => {}
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        if self.chrome.is_none() { return; }
        if self.hidden.is_some_and(|h| now - h > REST) { return self.on(Msg::Rest); }
        if !self.spoke && now - self.started > START { self.stop(); return self.next_program(); }
        if self.due.is_some_and(|d| d <= now) {
            // A page that is stuck would not make room for the next one either.
            if self.ping.is_some_and(|p| now - p.1 > Duration::from_secs(1)) { self.give_up(); return self.start(); }
            self.reload();
        }
        if let Some((at, n)) = self.settle && at <= now {
            self.settle = (n > 1).then(|| (now + SETTLE * 2, n - 1));
            // Only a new start makes a picture of what is there already.
            if self.visible { self.page("Page.stopScreencast", json!({})); self.page("Page.startScreencast", json!({ "format": "png" })); }
        }
        if self.session.is_none() || self.asking { return; }
        match self.ping {
            Some((_, at)) if now - at > HANG => {
                self.give_up();
                (self.emit)(Event::Failed("The page did not respond any more and was ended.".into()));
            }
            Some((_, at)) if self.again.is_none() && now - at > HANG / 2 => self.again = self.page("Runtime.evaluate", json!({ "expression": "1" })),
            None if self.visible && now - self.last_ping > Duration::from_secs(2) => {
                (self.last_ping, self.again) = (now, None);
                self.ping = self.page("Runtime.evaluate", json!({ "expression": "1" })).map(|id| (id, now));
            }
            _ => {}
        }
    }

    fn start(&mut self) {
        let Some(size) = self.size else { return };
        self.serial += 1;
        while let Some(p) = self.programs.first() {
            match Chrome::start(p, size.scale, self.serial, &self.tx) {
                Ok(mut c) => {
                    c.send(None, "Browser.setDownloadBehavior", json!({ "behavior": "deny" }));
                    c.send(None, "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }));
                    (self.chrome, self.started, self.spoke) = (Some(c), Instant::now(), false);
                    return;
                }
                Err(e) => { log::warn!("cannot start {}: {e}", p.display()); self.programs.remove(0); }
            }
        }
        (self.emit)(Event::Missing);
    }
    /// The browser did not come up; perhaps another one does.
    fn next_program(&mut self) {
        if !self.programs.is_empty() { let p = self.programs.remove(0); log::warn!("{} cannot show previews", p.display()); }
        self.start();
    }
    /// Ends a browser whose page does not react.
    fn give_up(&mut self) { if let Some(c) = &mut self.chrome { c.stuck = true; } self.stop(); }
    fn stop(&mut self) {
        self.chrome = None;
        (self.session, self.context, self.due, self.since, self.ping, self.picking) = (None, None, None, None, None, None);
        (self.asking, self.asked, self.gesture, self.held, self.refused) = (false, 0, false, 0, 0);
        (self.again, self.typed, self.copy) = (None, None, None);
        (self.copies, self.frames, self.setup, self.loading) = (HashSet::new(), HashSet::new(), HashSet::new(), None);
    }

    /// Sends something to the page.
    fn page(&mut self, method: &str, params: Value) -> Option<u64> { let s = self.session.clone()?; Some(self.chrome.as_mut()?.send(Some(&s), method, params)) }

    fn address(&self) -> String { format!("{ORIGIN}/{}", percent_encode(relative(&self.path, &self.root))) }
    fn fresh(&mut self) { (self.due, self.since, self.ping, self.asked, self.gesture) = (None, None, None, 0, false); if !std::mem::take(&mut self.blocked).is_empty() { (self.emit)(Event::Blocked(vec![])); } }
    fn navigate(&mut self) { if !self.setup.is_empty() { return; } self.fresh(); let u = self.address(); self.page("Page.navigate", json!({ "url": u })); }
    /// Loads the same page again, which keeps its position.
    fn reload(&mut self) { let p = self.ping; self.fresh(); self.ping = p; self.loading = self.page("Page.reload", json!({ "ignoreCache": true })); }
    fn metrics(&mut self) {
        let Some(s) = self.size else { return };
        let css = |v: u32| ((v as f32 / s.scale).round() as u32).max(1);
        self.page("Emulation.setDeviceMetricsOverride", json!({ "width": css(s.width), "height": css(s.height), "deviceScaleFactor": s.scale, "mobile": false }));
        self.settle = Some((Instant::now() + SETTLE, 8));
    }
    /// Pictures are only made, and time only passes, while the page is visible.
    fn watch(&mut self) {
        if self.visible {
            self.page("Page.setWebLifecycleState", json!({ "state": "active" }));
            self.page("Page.startScreencast", json!({ "format": "png" }));
        } else {
            self.page("Page.stopScreencast", json!({}));
            self.page("Page.setWebLifecycleState", json!({ "state": "frozen" }));
        }
    }

    fn input(&mut self, i: Input) {
        if self.asking { return; }
        let now = Instant::now();
        match i {
            Input::Move { x, y, mods } => { let h = self.held; self.page("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y, "modifiers": mods, "buttons": h })); }
            Input::Button { x, y, button, down, mods } => {
                if down {
                    let (n, at, px, py) = self.clicks;
                    let again = at.is_some_and(|t| now - t < Duration::from_millis(400)) && (px - x).abs() + (py - y).abs() < 5.0;
                    self.clicks = (if again { n + 1 } else { 1 }, Some(now), x, y);
                    self.held |= button.bit();
                } else { self.held &= !button.bit(); }
                (self.gesture, self.asked, self.lost) = (true, 0, 0);
                let (h, n) = (self.held, self.clicks.0.max(1));
                self.page("Input.dispatchMouseEvent", json!({ "type": if down { "mousePressed" } else { "mouseReleased" }, "x": x, "y": y, "button": button.name(), "buttons": h, "clickCount": n, "modifiers": mods }));
            }
            Input::Wheel { x, y, dx, dy, mods } => { self.page("Input.dispatchMouseEvent", json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": dx, "deltaY": dy, "modifiers": mods })); }
            Input::Key { down, repeat, key, code, number, text, mods } => {
                if down { (self.gesture, self.asked) = (true, 0); }
                let kind = if !down { "keyUp" } else if text.is_some() { "keyDown" } else { "rawKeyDown" };
                let mut p = json!({ "type": kind, "key": key, "code": code, "windowsVirtualKeyCode": number, "nativeVirtualKeyCode": number, "modifiers": mods, "autoRepeat": repeat });
                if let Some(t) = text.filter(|_| down) { p["text"] = t.into(); }
                self.typed = self.page("Input.dispatchKeyEvent", p);
            }
            Input::Text(t) => { self.typed = self.page("Input.insertText", json!({ "text": t })); }
            Input::SelectAll | Input::Undo | Input::Redo => {
                let c = match i { Input::SelectAll => "selectAll", Input::Undo => "undo", _ => "redo" };
                self.typed = self.page("Input.dispatchKeyEvent", json!({ "type": "rawKeyDown", "commands": [c] }));
            }
        }
    }

    fn message(&mut self, v: Value) {
        if let Some(id) = v["id"].as_u64() {
            if self.setup.remove(&id) {
                if !v["error"].is_null() { log::warn!("the browser refused a setting: {}", v["error"]["message"]); }
                if self.setup.is_empty() { self.navigate(); }
            }
            if self.ping.is_some_and(|p| p.0 == id) || self.again == Some(id) { (self.ping, self.again) = (None, None); }
            if self.typed == Some(id) { self.typed = None; if let Some(cut) = self.copy.take() { self.on(Msg::Copy { cut }); } }
            // Too early while the previous load is still under way.
            if self.loading == Some(id) {
                self.loading = None;
                if v["error"].is_null() { self.refused = 0; } else {
                    self.refused += 1;
                    // The previous one never ends: its scripts are stuck.
                    if self.refused > 4 { self.give_up(); return self.start(); }
                    self.due = Some(Instant::now() + PAUSE);
                }
            }
            if self.copies.remove(&id) && let Some(s) = v["result"]["result"]["value"].as_str().filter(|s| !s.is_empty()) { (self.emit)(Event::Copied(s.into())); }
            return;
        }
        let (p, session) = (&v["params"], v["sessionId"].as_str().unwrap_or("").to_owned());
        let main = self.session.as_deref() == Some(&*session);
        let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
        match v["method"].as_str().unwrap_or("") {
            "Target.attachedToTarget" => self.attached(p),
            "Fetch.requestPaused" => self.serve(&session, p),
            "Page.screencastFrame" if main => {
                let n = p["sessionId"].clone();
                let picture = p["data"].as_str().and_then(|d| B64.decode(d).ok()).and_then(|b| image::load_from_memory_with_format(&b, image::ImageFormat::Png).ok());
                if let Some(i) = picture {
                    let i = i.into_rgba8();
                    // One of the right size: a last one in case something is still changing.
                    if let (Some(s), Some((at, _))) = (self.size, self.settle) && i.width().abs_diff(s.width) <= 2 && i.height().abs_diff(s.height) <= 2 { self.settle = Some((at, 1)); }
                    (self.emit)(Event::Frame { width: i.width(), height: i.height(), rgba: i.into_raw() });
                }
                // Only now may the next one come, so a slow display is never flooded.
                self.page("Page.screencastFrameAck", json!({ "sessionId": n }));
            }
            "Page.frameNavigated" if main && p["frame"]["parentId"].is_null() => {
                let url = text(&p["frame"]["url"]);
                // What the previous page was asked is not answered any more.
                (self.picking, self.ping, self.typed) = (None, None, None);
                // Some refusals end on a page of the browser's own, such as its warning about forms.
                if !url.starts_with(ORIGIN) && !url.starts_with("about:") {
                    self.lost += 1;
                    if self.lost <= 3 { self.navigate(); } else { self.stop(); (self.emit)(Event::Failed("The page keeps leading to an address outside of the preview.".into())); }
                    return;
                }
                let at = url.strip_prefix(ORIGIN).map(|u| percent_decode(u.split(['?', '#']).next().unwrap_or("").trim_start_matches('/')));
                let place = at.filter(|p| *p != relative(&self.path, &self.root));
                if place != self.place { self.place = place.clone(); (self.emit)(Event::Place(place)); }
            }
            "Page.loadEventFired" if main => self.settle = Some((Instant::now() + SETTLE, self.settle.map_or(1, |s| s.1))),
            "Page.windowOpen" => { let u = text(&p["url"]); self.leave(&u, true); }
            "Page.frameRequestedNavigation" if main => { let u = text(&p["url"]); if u.starts_with("mailto:") { self.leave(&u, true); } }
            "Page.javascriptDialogOpening" => {
                let kind = match p["type"].as_str() { Some("alert") => Ask::Alert, Some("confirm") => Ask::Confirm, Some("prompt") => Ask::Prompt, _ => { self.page("Page.handleJavaScriptDialog", json!({ "accept": true })); return; } };
                self.asked += 1;
                // Nobody can answer a hidden page, and no page may keep on asking.
                if !self.visible || self.asked > 5 { self.page("Page.handleJavaScriptDialog", json!({ "accept": false })); return; }
                self.asking = true;
                let cut = |v: &Value| v.as_str().unwrap_or("").chars().take(2000).collect::<String>();
                (self.emit)(Event::Ask { kind, text: cut(&p["message"]), value: cut(&p["defaultPrompt"]) });
            }
            // Comes before those of the next page, unlike `frameNavigated`.
            "Runtime.executionContextsCleared" if main => self.context = None,
            // Answered, or its page is gone.
            "Page.javascriptDialogClosed" => self.asking = false,
            "Runtime.executionContextCreated" if main && p["context"]["name"] == "relay" && p["context"]["auxData"]["frameId"] == *self.frame => self.context = p["context"]["id"].as_i64(),
            "Runtime.bindingCalled" if p["name"] == "relay" => {
                let Ok(m) = serde_json::from_str::<Value>(p["payload"].as_str().unwrap_or("")) else { return };
                if let Some(c) = m["cursor"].as_str() { return (self.emit)(Event::Cursor(c.into())); }
                let Some(o) = m["options"].as_array() else { return };
                let options = o.iter().map(|o| Choice { label: text(&o[0]), enabled: o[1] == true }).collect();
                let rect = [0, 1, 2, 3].map(|i| m["rect"][i].as_f64().unwrap_or(0.0) as f32);
                self.picking = p["executionContextId"].as_i64().map(|c| (session, c));
                (self.emit)(Event::Choose { rect, options, selected: m["selected"].as_u64().unwrap_or(0) as usize });
            }
            "Inspector.targetCrashed" if main => { self.stop(); (self.emit)(Event::Failed("The page has crashed.".into())); }
            _ => {}
        }
    }

    /// The page, a frame of another origin or a worker; each waits to be set up.
    fn attached(&mut self, p: &Value) {
        let (Some(s), kind) = (p["sessionId"].as_str().map(String::from), p["targetInfo"]["type"].as_str().unwrap_or("")) else { return };
        let Some(c) = &mut self.chrome else { return };
        let page = kind == "page";
        let first = c.next + 1;
        if page && self.session.is_some() { c.send(None, "Target.closeTarget", json!({ "targetId": p["targetInfo"]["targetId"] })); return; }
        // Above all, no request passes unseen.
        c.send(Some(&s), "Fetch.enable", json!({ "patterns": [{ "urlPattern": "*" }] }));
        c.send(Some(&s), "Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }));
        if page || kind == "iframe" {
            self.frames.insert(s.clone());
            c.send(Some(&s), "Page.enable", json!({}));
            c.send(Some(&s), "Runtime.enable", json!({}));
            c.send(Some(&s), "Page.addScriptToEvaluateOnNewDocument", json!({ "source": WITHOUT, "runImmediately": true }));
        }
        if page {
            c.send(Some(&s), "Runtime.addBinding", json!({ "name": "relay", "executionContextName": "relay" }));
            c.send(Some(&s), "Page.addScriptToEvaluateOnNewDocument", json!({ "source": HELPER, "worldName": "relay" }));
            c.send(Some(&s), "Storage.overrideQuotaForOrigin", json!({ "origin": ORIGIN, "quotaSize": QUOTA }));
            c.send(Some(&s), "Emulation.setFocusEmulationEnabled", json!({ "enabled": true }));
        }
        c.send(Some(&s), "Runtime.runIfWaitingForDebugger", json!({}));
        if page {
            self.frame = p["targetInfo"]["targetId"].as_str().unwrap_or("").into();
            self.session = Some(s);
            self.metrics();
            self.watch();
            self.setup = (first..=self.chrome.as_ref().map_or(0, |c| c.next)).collect();
        }
    }

    /// The only place where a page gets anything from.
    fn serve(&mut self, session: &str, p: &Value) {
        let (id, url) = (p["requestId"].as_str().unwrap_or("").to_owned(), p["request"]["url"].as_str().unwrap_or("").to_owned());
        let document = p["resourceType"] == "Document" && p["frameId"] == *self.frame;
        let Some(c) = &mut self.chrome else { return };
        let Some(rest) = url.strip_prefix(ORIGIN).filter(|r| r.is_empty() || r.starts_with(['/', '?', '#'])) else {
            // Aborting leaves the current page as it is.
            c.send(Some(session), "Fetch.failRequest", json!({ "requestId": id, "errorReason": if document { "Aborted" } else { "BlockedByClient" } }));
            if document { if p["request"]["method"] == "GET" { self.leave(&url, false); } return; }
            let host = url.split("://").nth(1).and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or("").rsplit('@').next().unwrap_or("").to_owned();
            if !host.is_empty() && self.frames.contains(session) && self.blocked.len() < 20 && self.blocked.insert(host) { (self.emit)(Event::Blocked(self.blocked.iter().cloned().collect())); }
            return;
        };
        if document && !std::mem::take(&mut self.blocked).is_empty() { (self.emit)(Event::Blocked(vec![])); }
        let mut path = percent_decode(rest.split(['?', '#']).next().unwrap_or("").trim_start_matches('/'));
        if path.is_empty() || path.ends_with('/') { path.push_str("index.html"); }
        if path == relative(&self.path, &self.root) {
            // A template with another name is a page all the same.
            let (html, kind) = (self.html.clone().into_bytes(), if mime(&path).contains("html") { path } else { "page.html".into() });
            return self.reply(session, &id, &kind, Some(html));
        }
        let get = matches!(p["request"]["method"].as_str(), Some("GET" | "HEAD"));
        // Hidden files hold settings and secrets, not parts of a page.
        if !get || !allowed(&path) { return self.reply(session, &id, &path, None); }
        let (tx, serial, session) = (self.tx.clone(), self.serial, session.to_owned());
        let full = format!("{}/{path}", self.root.trim_end_matches('/'));
        (self.fetch)(full, Box::new(move |data| { let _ = tx.send(Msg::Served { serial, session, request: id, path, data }); }));
    }

    fn reply(&mut self, session: &str, request: &str, path: &str, data: Option<Vec<u8>>) {
        let Some(c) = &mut self.chrome else { return };
        let (code, kind, body) = match data { Some(b) => (200, mime(path), b), None => (404, "text/plain; charset=utf-8", b"Not found in this folder".to_vec()) };
        c.send(Some(session), "Fetch.fulfillRequest", json!({ "requestId": request, "responseCode": code, "body": B64.encode(body),
            "responseHeaders": [{ "name": "Content-Type", "value": kind }, { "name": "Cache-Control", "value": "no-store" }] }));
    }

    /// A link to somewhere else. Pages of this folder open in place.
    fn leave(&mut self, url: &str, window: bool) {
        if window && url.starts_with(&format!("{ORIGIN}/")) { let u = url.to_owned(); if std::mem::take(&mut self.gesture) { self.page("Page.navigate", json!({ "url": u })); } return; }
        if ["https://", "http://", "mailto:"].iter().any(|s| url.starts_with(s)) && std::mem::take(&mut self.gesture) { (self.emit)(Event::Link(url.into())); }
    }
}

fn relative<'a>(path: &'a str, root: &str) -> &'a str { path.strip_prefix(root.trim_end_matches('/')).unwrap_or(path).trim_start_matches('/') }

/// Whether a page may ask for this path at all. The caller of `Fetch` checks
/// again where it really leads.
fn allowed(path: &str) -> bool { !path.contains(['\\', '\0']) && !path.split('/').any(|p| p.starts_with('.') && p != ".well-known") }

fn mime(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or("");
    match name.rsplit_once('.').map(|e| e.1.to_ascii_lowercase()).as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8", Some("xhtml") => "application/xhtml+xml; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "text/javascript; charset=utf-8", Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8", Some("webmanifest") => "application/manifest+json", Some("xml") => "text/xml; charset=utf-8",
        Some("txt" | "md" | "csv" | "ts" | "jsx" | "tsx" | "vtt") => "text/plain; charset=utf-8", Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml", Some("png") => "image/png", Some("jpg" | "jpeg") => "image/jpeg", Some("gif") => "image/gif", Some("webp") => "image/webp",
        Some("avif") => "image/avif", Some("ico") => "image/x-icon", Some("bmp") => "image/bmp",
        Some("woff") => "font/woff", Some("woff2") => "font/woff2", Some("ttf") => "font/ttf", Some("otf") => "font/otf",
        Some("mp3") => "audio/mpeg", Some("wav") => "audio/wav", Some("ogg") => "audio/ogg", Some("mp4") => "video/mp4", Some("webm") => "video/webm", Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_abandoned_profiles_are_removed() {
        let d = tempfile::tempdir().unwrap();
        let make = |n: &str, lock: bool| { let p = d.path().join(n); std::fs::create_dir_all(p.join("Default")).unwrap(); lock.then(|| std::fs::File::create(p.join(LOCK)).unwrap()) };
        let used = make("relay-web-used", true).unwrap();
        used.lock().unwrap();
        make("relay-web-left", true);
        // Just made, or not made by Relay.
        make("relay-web-new", false);
        make("other", true);
        sweep(d.path());
        let mut left: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["other", "relay-web-new", "relay-web-used"]);
    }
}
