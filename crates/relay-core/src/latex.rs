//! Compiles LaTeX documents for previews, on the machine that stores them.
//!
//! Everything is written to a private temporary folder; the project itself is
//! only read. Unsaved text is placed in an overlay that TeX searches first.
//! TeX runs without access to other programs and may write to that folder only.
//! LuaTeX cannot be confined like this and needs the user's consent.

use crate::machine::*;
use crate::path::{extension, is_within, join, name, normalize, parent, relative};
use regex::Regex;
use futures::StreamExt;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

const TIME_LIMIT: Duration = Duration::from_secs(90);
const MAX_PDF: u64 = 256 << 20;
const MAX_TEXT: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TexEngine { Pdf, Xe, Lua }

impl TexEngine {
    fn program(self) -> &'static str { match self { Self::Pdf => "pdflatex", Self::Xe => "xelatex", Self::Lua => "lualatex" } }
    pub fn title(self) -> &'static str { match self { Self::Pdf => "pdfLaTeX", Self::Xe => "XeLaTeX", Self::Lua => "LuaLaTeX" } }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem { pub at: Option<(String, Option<usize>)>, pub text: String, pub error: bool }

impl Problem { fn general(text: impl Into<String>) -> Self { Self { at: None, text: text.into(), error: true } } }

#[derive(Debug)]
pub struct Output {
    /// Present even after errors if TeX could continue.
    pub pdf: Option<Vec<u8>>,
    pub problems: Vec<Problem>,
    pub engine: TexEngine,
    /// Whether TeX could see nothing but the document's folder and its own files.
    pub confined: bool,
}

#[derive(Debug)]
pub enum Refusal {
    /// The document asks for LuaLaTeX, which can change files.
    NeedsConsent,
    /// It uses files outside of its folder; these are some of them. Without
    /// any, there is no telling, as nothing on this machine confines TeX.
    Outside(Vec<String>),
    /// Something is missing on the machine; the text says what to install.
    Missing(String),
    Cancelled,
    Fs(FsError),
}
impl From<FsError> for Refusal { fn from(e: FsError) -> Self { Self::Fs(e) } }

/// Text being edited, by path, that replaces the content of files.
pub type Unsaved = HashMap<String, String>;

/// The temporary folder of one preview, with what is known from earlier runs.
pub struct Workdir { machine: Arc<dyn Machine>, dir: String, bibliography: u64, index: u64 }

impl Workdir {
    pub async fn new(machine: Arc<dyn Machine>) -> FsResult<Self> {
        let dir = if machine.id().is_local() {
            sweep(&std::env::temp_dir());
            let mut n: u64 = rand::random();
            loop {
                let p = std::env::temp_dir().join(format!("relay-latex-{n:016x}"));
                #[cfg(unix)]
                let made = std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&p);
                #[cfg(not(unix))]
                let made = std::fs::create_dir(&p);
                match made {
                    Ok(()) => break crate::path::from_native(&p),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n = n.wrapping_add(1),
                    Err(e) => return Err(e.into()),
                }
            }
        } else {
            let o = machine.exec(&Job::script("umask 077; find \"${TMPDIR:-/tmp}\" -maxdepth 1 -type d -user \"$(id -u)\" -name 'relay-latex-??????????' -mtime +2 -exec rm -rf {} + 2>/dev/null; mktemp -d \"${TMPDIR:-/tmp}/relay-latex-XXXXXXXXXX\"")).await?;
            let d = o.text().trim().to_owned();
            if !o.ok() || !d.starts_with('/') { return Err(FsError::Other(format!("cannot create a temporary folder: {}", o.err_text()))); }
            d
        };
        for d in ["out", "src"] { machine.mkdir(&join(&dir, d)).await?; }
        Ok(Self { machine, dir, bibliography: 0, index: 0 })
    }
    pub fn path(&self) -> &str { &self.dir }
    /// Whether the system has cleaned the folder up meanwhile.
    pub async fn is_gone(&self) -> bool { matches!(self.machine.stat(&join(&self.dir, "out")).await, Err(FsError::NotFound)) }
    /// Deletes the folder. Not done on drop, since it may take a connection.
    pub async fn remove(self) {
        // Only ever what `new` created.
        if name(&self.dir).starts_with("relay-latex-") { let _ = self.machine.remove_tree(&self.dir).await; }
    }
}

/// Removes folders left by a crash. One in use is touched by every compilation.
fn sweep(temp: &std::path::Path) {
    let old = |e: &std::fs::DirEntry| e.metadata().is_ok_and(|m| m.is_dir() && m.modified().is_ok_and(|t| t.elapsed().is_ok_and(|d| d > Duration::from_secs(3 * 86400))));
    let ours = |e: &std::fs::DirEntry| e.file_name().to_str().and_then(|n| n.strip_prefix("relay-latex-")).is_some_and(|n| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit()));
    for e in std::fs::read_dir(temp).into_iter().flatten().flatten().filter(|e| ours(e) && old(e)) { let _ = std::fs::remove_dir_all(e.path()); }
}

// ---- finding the main document ------------------------------------------

static MAGIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?mi)^\s*%\s*!\s*TeX\s+(?:TS-)?(root|program)\s*=\s*(.+?)\s*$").unwrap());
static CLASS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^%\n]*\\document(?:class|style)\b").unwrap());
static INCLUDES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^%\n]*?\\(?:input|include|subfile|subfileinclude|import|subimport)\b\s*(?:\{([^}]*)\})?\s*\{?([^}\s]*)\}?").unwrap());

fn magic<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    // Only at the top, as in other editors.
    let end = text.char_indices().filter(|c| c.1 == '\n').nth(19).map_or(text.len(), |c| c.0);
    MAGIC.captures_iter(&text[..end]).find(|c| c[1].eq_ignore_ascii_case(key)).map(|c| c.get(2).unwrap().as_str())
}

/// Whether `text` pulls in the file `target`, both given by path.
fn includes(text: &str, from: &str, target: &str) -> bool {
    let dir = parent(from).unwrap_or("/");
    INCLUDES.captures_iter(text).any(|c| {
        let (a, b) = (c.get(1).map_or("", |m| m.as_str().trim()), c.get(2).map_or("", |m| m.as_str().trim()));
        [a.to_owned(), b.to_owned(), join(a, b)].iter().filter(|p| !p.is_empty()).any(|p| {
            let p = normalize(&if p.starts_with('/') { p.clone() } else { join(dir, p) });
            p == target || p + ".tex" == target
        })
    })
}

/// The document to compile for `file`: itself, or the one that includes it.
/// Looks no further up than `top`.
pub async fn main_document(m: &dyn Machine, file: &str, unsaved: &Unsaved, top: &str) -> String {
    let read = |p: String| async move {
        if let Some(t) = unsaved.get(&p) { return Some((p, t.clone())); }
        if m.stat(&p).await.ok()?.size > 2 << 20 { return None; }
        let b = m.read(&p, 2 << 20).await.ok()?;
        Some((p, String::from_utf8_lossy(&b).into_owned()))
    };
    let Some((_, text)) = read(file.to_owned()).await else { return file.to_owned() };
    let mut dir = parent(file).unwrap_or("/").to_owned();
    if let Some(r) = magic(&text, "root") {
        let p = normalize(&if r.starts_with('/') { r.to_owned() } else { join(&dir, r) });
        return if extension(&p).is_empty() { p + ".tex" } else { p };
    }
    if CLASS.is_match(&text) { return file.to_owned(); }
    for _ in 0..4 {
        let Ok(list) = m.list(&dir).await else { break };
        let tex = list.into_iter().filter(|e| e.kind == Kind::File && extension(&e.name).eq_ignore_ascii_case("tex")).take(60).map(|e| read(join(&dir, &e.name)));
        let all: HashMap<String, String> = futures::future::join_all(tex).await.into_iter().flatten().collect();
        let mut mains: Vec<&String> = all.iter().filter(|(_, t)| CLASS.is_match(t)).map(|x| x.0).collect();
        mains.sort();
        // Chapters may be included directly or through other files.
        let reaches = |main: &str| {
            let (mut todo, mut seen) = (vec![main.to_owned()], std::collections::HashSet::new());
            while let Some(p) = todo.pop() {
                if !seen.insert(p.clone()) { continue; }
                let Some(t) = all.get(&p) else { continue };
                if includes(t, main, file) { return true; }
                todo.extend(all.keys().filter(|k| includes(t, main, k)).cloned());
            }
            false
        };
        if let Some(p) = mains.iter().find(|p| reaches(p)) { return p.to_string(); }
        if let [only] = mains[..] { return only.clone(); }
        if let Some(p) = mains.iter().find(|p| name(p).eq_ignore_ascii_case("main.tex")) { return p.to_string(); }
        if !mains.is_empty() || dir == top || !is_within(&dir, top) { break; }
        match parent(&dir) { Some(p) => dir = p.to_owned(), None => break }
    }
    file.to_owned()
}

fn wanted_engine(text: &str) -> TexEngine {
    if let Some(p) = magic(text, "program") {
        let p = p.to_lowercase();
        return if p.contains("lua") { TexEngine::Lua } else if p.contains("xe") { TexEngine::Xe } else { TexEngine::Pdf };
    }
    static LUA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^%\n]*(\\directlua|\\usepackage(\[[^\]]*\])?\{[^}]*\b(luacode|luatexja|luatexbase)\b)").unwrap());
    static XE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[^%\n]*\\usepackage(\[[^\]]*\])?\{[^}]*\b(fontspec|unicode-math|polyglossia|xeCJK|xltxtra)\b").unwrap());
    if LUA.is_match(text) { TexEngine::Lua } else if XE.is_match(text) { TexEngine::Xe } else { TexEngine::Pdf }
}

// ---- running programs ---------------------------------------------------

/// TeX is often installed where only login shells look.
const SH_PATH: &str = "for d in /Library/TeX/texbin /usr/local/texlive/*/bin/* /opt/texlive/*/bin/* \"$HOME\"/texlive/*/bin/* \"$HOME\"/.TinyTeX/bin/* /usr/local/bin /opt/homebrew/bin; do [ -d \"$d\" ] && PATH=\"$PATH:$d\"; done; export PATH; ";
/// A runaway document must not fill the disk or keep a server busy.
const SH_LIMITS: &str = "ulimit -t 80 2>/dev/null; ulimit -f 1048576 2>/dev/null; ";

/// What a compilation may see of the machine it runs on.
#[derive(Clone, Debug)]
pub struct Reach {
    /// The folder with everything that belongs to the document.
    pub root: String,
    /// Consent to LuaLaTeX, and to reading files outside of `root`.
    pub lua: bool,
    pub outside: bool,
}

/// Hides the user's files from TeX, except for the document's folder and what
/// TeX itself needs, where Bubblewrap is installed. `$1` is the document's
/// folder, `$2` the temporary one, `$3` tells whether TeX may keep caches.
const CONFINE: &str = r#"[ -n "${HOME:-}" ] && command -v bwrap >/dev/null 2>&1 || exit 1
    r=$1 w=$2 c=$3 doc=$4; shift 4
    n='
'
    set -- "$@" --unshare-all --die-with-parent --new-session --ro-bind / / --dev /dev --proc /proc
    for d in /home /root /tmp /var/tmp /run /mnt /media /srv "$HOME"; do [ -d "$d" ] && [ ! -L "$d" ] && set -- "$@" --tmpfs "$d"; done
    set -- "$@" --ro-bind "$r" "$r"
    # Settings, repositories and keys in the project are no part of a document, unless it lies there.
    IFS=$n; set -f
    for t in "$r" "$doc"; do
        [ "$t" = "$r" ] || set -- "$@" --ro-bind "$t" "$t"
        for f in $(find "$t" -mindepth 1 -maxdepth 3 \( -name '.?*' -o -name '*.pem' -o -name '*.key' -o -name 'id_rsa*' -o -name 'id_ed25519*' \) -prune -print 2>/dev/null | head -n 400); do
            case $f in "$t"/*) if [ -L "$f" ]; then :; elif [ -d "$f" ]; then set -- "$@" --tmpfs "$f"; elif [ -e "$f" ]; then set -- "$@" --ro-bind /dev/null "$f"; fi;; esac
        done
        [ "$r" != "$doc" ] || break
    done
    unset IFS; set +f
    for d in "$HOME"/texlive "$HOME"/.TinyTeX "$HOME"/texmf "$HOME"/.fonts "$HOME"/.local/share/fonts "$HOME"/.config/fontconfig "$HOME"/.cache/fontconfig /run/current-system /run/opengl-driver; do [ -d "$d" ] && set -- "$@" --ro-bind "$d" "$d"; done
    for d in "$HOME"/.texlive*; do [ -d "$d" ] && set -- "$@" "--$c" "$d" "$d"; done
    set -- "$@" --bind "$w" "$w"
    bwrap "$@" true >/dev/null 2>&1 || exit 1
    for a in "$@"; do printf '%s\n' "$a"; done"#;

/// The arguments for Bubblewrap, or `None` where it is missing or not allowed.
async fn confine(m: &dyn Machine, root: &str, dir: &str, work: &str, caches: bool) -> Option<Vec<String>> {
    if m.id().is_windows() || cfg!(target_os = "macos") && m.id().is_local() || root.contains('\n') || dir.contains('\n') { return None; }
    let bind = if caches { "bind" } else { "ro-bind" };
    let o = m.exec(&Job::program("sh", ["-c", CONFINE, "sh", root, work, bind, dir]).time(Duration::from_secs(20))).await.ok()?;
    o.ok().then(|| o.text().lines().map(String::from).collect())
}

struct Runner { m: Arc<dyn Machine>, confined: Option<Vec<String>>, cancel: watch::Receiver<bool>, end: tokio::time::Instant }

impl Runner {
    /// Runs to the end and returns the exit code and the last part of the output.
    async fn run(&self, mut job: Job) -> Result<(Option<i32>, String), Refusal> {
        if let (Some(c), What::Program(p, args)) = (&self.confined, &mut job.what) {
            let own = std::mem::take(args);
            args.extend(c.iter().cloned().chain(["--chdir".into(), job.dir.clone().unwrap_or_else(|| "/".into()), "--".into(), std::mem::replace(p, "bwrap".into())]).chain(own));
        }
        let job = job.before(format!("{SH_PATH}{SH_LIMITS}"));
        let (tx, mut rx) = mpsc::channel(64);
        let (stop, stopped) = watch::channel(false);
        let m = self.m.clone();
        let job = async move { m.spawn(&job, tx, stopped).await };
        let mut user = self.cancel.clone();
        let watcher = async {
            let r = tokio::select! {
                _ = cancelled_by(&mut user) => Refusal::Cancelled,
                _ = tokio::time::sleep_until(self.end) => Refusal::Missing(format!("Stopped after {} seconds. The document may contain an endless loop.", TIME_LIMIT.as_secs())),
            };
            stop.send_replace(true);
            r
        };
        let read = async {
            let (mut out, mut code) = (Vec::new(), None);
            while let Some(e) = rx.recv().await {
                match e {
                    ProcEvent::Output(b) => { out.extend(b); if out.len() > 128 << 10 { out.drain(..out.len() - (64 << 10)); } }
                    ProcEvent::Exit(c) => code = c,
                }
            }
            (code, String::from_utf8_lossy(&out).into_owned())
        };
        let work = async { tokio::join!(job, read) };
        tokio::pin!(work, watcher);
        tokio::select! {
            (r, out) = &mut work => { r?; Ok(out) }
            // Wait for the processes to be gone before the folder is used again.
            why = &mut watcher => { let _ = tokio::time::timeout(Duration::from_secs(8), work).await; Err(why) }
        }
    }
}

const TOOLS: [&str; 6] = ["pdflatex", "xelatex", "lualatex", "bibtex", "biber", "makeindex"];

async fn tools(m: &dyn Machine) -> FsResult<Vec<String>> {
    #[cfg(windows)]
    if m.id().is_windows() { return Ok(TOOLS.iter().filter(|t| crate::local::find_program(t).is_some()).map(|t| t.to_string()).collect()); }
    let script = format!("{SH_PATH}for p in {} pacman apt-get dnf zypper apk brew; do command -v $p >/dev/null 2>&1 && echo $p; done; true", TOOLS.join(" "));
    Ok(m.exec(&Job::script(script)).await?.text().split_whitespace().map(String::from).collect())
}

fn install_hint(tools: &[String], engine: TexEngine) -> String {
    let has = |t: &str| tools.iter().any(|x| x == t);
    let xe = engine != TexEngine::Pdf;
    let c = if has("pacman") { if xe { "sudo pacman -S texlive-latexextra texlive-xetex texlive-luatex" } else { "sudo pacman -S texlive-latexextra" } }
        else if has("apt-get") { if xe { "sudo apt install texlive-latex-extra texlive-xetex texlive-luatex" } else { "sudo apt install texlive-latex-extra" } }
        else if has("dnf") { "sudo dnf install texlive-scheme-medium" } else if has("zypper") { "sudo zypper install texlive-scheme-medium" }
        else if has("apk") { "sudo apk add texlive-full" } else if has("brew") { "brew install --cask mactex-no-gui" } else { "" };
    if c.is_empty() { "Install TeX Live or MiKTeX there to preview LaTeX documents.".into() } else { format!("Install it there with:\n{c}") }
}

// ---- compiling ----------------------------------------------------------

/// Compiles `main`.
pub async fn compile(w: &mut Workdir, main: &str, unsaved: &Unsaved, reach: &Reach, cancel: watch::Receiver<bool>) -> Result<Output, Refusal> {
    let m = w.machine.clone();
    let (dir, out, src) = (parent(main).unwrap_or("/").to_owned(), join(&w.dir, "out"), join(&w.dir, "src"));
    let job = name(main).rsplit_once('.').map_or(name(main), |x| x.0).to_owned();
    let mut run = Runner { m: m.clone(), confined: None, cancel, end: tokio::time::Instant::now() + TIME_LIMIT };

    let text = match unsaved.get(main) { Some(t) => t.clone(), None => String::from_utf8_lossy(&m.read(main, 64 << 20).await?).into_owned() };
    let have = tools(&*m).await?;
    let found = |e: TexEngine| have.iter().any(|t| t == e.program());
    let mut engine = wanted_engine(&text);
    // XeLaTeX compiles most documents written for pdfLaTeX.
    if engine == TexEngine::Pdf && !found(engine) && found(TexEngine::Xe) { engine = TexEngine::Xe; }
    if !found(engine) { return Err(Refusal::Missing(format!("{} is not installed on this machine. {}", engine.title(), install_hint(&have, engine)))); }
    if engine == TexEngine::Lua && !reach.lua { return Err(Refusal::NeedsConsent); }
    // The folder may be given by way of a link, which would not lead anywhere in there.
    let root = if is_within(&dir, &reach.root) { reach.root.clone() } else { dir.clone() };
    if !reach.outside && m.canonicalize(&root).await.is_ok_and(|r| r == root) {
        let own = m.canonicalize(&dir).await.is_ok_and(|d| d == dir);
        run.confined = confine(&*m, &root, if own { &dir } else { &root }, &w.dir, engine == TexEngine::Lua).await;
    }
    let scope = Scope { m: &*m, dir: &dir, root: &root, work: w.dir.clone(), open: reach.outside, seen: Default::default() };
    // TeX itself keeps the list of what it has read, and only once it has. So
    // that is no protection by itself. LuaLaTeX has been agreed to already.
    if engine != TexEngine::Lua && run.confined.is_none() && !reach.outside { return Err(Refusal::Outside(vec![])); }

    // Unsaved text goes where TeX looks first.
    match m.remove_tree(&src).await { Ok(()) | Err(FsError::NotFound) => {} Err(e) => return Err(e.into()) }
    m.mkdir(&src).await?;
    let mut source = main.to_owned();
    for (p, t) in unsaved.iter().filter(|(p, _)| is_within(p, &dir)) {
        let to = join(&src, relative(p, &dir));
        make_dirs(&*m, &src, &to).await?;
        m.create_new(&to, t.as_bytes(), Some(0o600)).await?;
        if p == main { source = to; }
    }
    let sep = if m.id().is_windows() { ";" } else { ":" };
    // A trailing separator adds the default places.
    let search = format!("{src}{sep}.{sep}{dir}{sep}");
    let file = |ext: &str| join(&out, &format!("{job}.{ext}"));
    let _ = m.remove_file(&file("pdf")).await;

    let tex = |search: &str| Job::program(engine.program(), ["-no-shell-escape", "-interaction=nonstopmode", "-file-line-error", "-recorder"].map(String::from).into_iter()
        .chain([format!("-output-directory={out}"), format!("-jobname={job}"), source.clone()])).dir(&*dir)
        .env("TEXINPUTS", search).env("openout_any", "p").env("MKTEXFMT", "0").env("max_print_line", "2000").env("error_line", "254").env("half_error_line", "238");
    let mut notes = Vec::new();
    let (mut passes, mut folders) = (0, 0);
    let mut before = generated(&*m, &file).await;
    let log = loop {
        let (code, said) = run.run(tex(&search)).await?;
        // Neither the pages nor the messages are shown then: both can contain what was read.
        let list = match m.read(&file("fls"), MAX_TEXT).await { Ok(t) => String::from_utf8_lossy(&t).into_owned(), Err(FsError::NotFound) => String::new(), Err(e) => return Err(e.into()) };
        // Pages without such a list are not to be trusted.
        if !reach.outside && !list.lines().any(|l| l.starts_with("INPUT ")) && m.stat(&file("pdf")).await.is_ok() { return Err(Refusal::Outside(vec![])); }
        scope.check(list.lines().filter_map(|l| l.strip_prefix("INPUT "))).await?;
        let log = match m.read(&file("log"), MAX_TEXT).await { Ok(l) => String::from_utf8_lossy(&l).into_owned(), Err(FsError::NotFound) => said.clone(), Err(e) => return Err(e.into()) };
        if said.contains("can't find the format file") {
            return Err(Refusal::Missing(format!("{} is only partly installed on this machine: its format file is missing. {}", engine.title(), install_hint(&have, engine))));
        }
        // Where TeX is confined, such files are only missing.
        static MISSED: LazyLock<Regex> = LazyLock::new(|| Regex::new("[`'\"]([^`'\"\n]+)['\"]|^No file (.+)\\.$|\\(file ([^)]+)\\)").unwrap());
        if run.confined.is_some() { scope.check(log.lines().filter(|l| l.contains("find") || l.contains("found") || l.contains("load") || l.contains("open") || l.starts_with("No file")).flat_map(|l| MISSED.captures_iter(l)).map(|c| c.iter().skip(1).flatten().next().map_or("", |x| x.as_str()))).await?; }
        // `\include{chapters/one}` writes to a folder of that name.
        static FOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"I can't write on file `([^']+)'").unwrap());
        if folders < 40 && let Some(c) = FOLDER.captures(&log) {
            let to = normalize(&join(&out, &c[1]));
            if is_within(&to, &out) && c[1].contains('/') && make_dirs(&*m, &out, &to).await? { folders += 1; continue; }
        }
        passes += 1;
        if code.is_none() || passes >= 6 { break log; }
        let after = generated(&*m, &file).await;
        let mut again = after.hash != before.hash;
        again |= bibliography(w, &run, &have, &after, &scope, &src, &out, &job, &mut notes).await?;
        if let Some(i) = &after.index && hash(i) != w.index {
            w.index = hash(i);
            if have.iter().any(|t| t == "makeindex") { run.run(Job::program("makeindex", ["-q", &format!("{job}.idx")]).dir(&*out)).await?; again = true; }
            else { notes.push(Problem { at: None, text: "makeindex is not installed on this machine; the index is missing.".into(), error: false }); }
        }
        before = after;
        if !again { break log; }
    };
    let mut problems = problems(&log, &dir, &src, main);
    problems.extend(notes);
    let pdf = match m.stat(&file("pdf")).await {
        Ok(s) if s.size > MAX_PDF => { problems.insert(0, Problem::general("The document is too large to preview.")); None }
        Ok(_) => Some(m.read(&file("pdf"), MAX_PDF).await?),
        Err(FsError::NotFound) => None,
        Err(e) => return Err(e.into()),
    };
    if pdf.is_none() && !problems.iter().any(|p| p.error) { problems.push(Problem::general(if log.contains("No pages of output") { "The document has no pages." } else { "LaTeX did not produce a document." })); }
    Ok(Output { pdf, problems, engine, confined: run.confined.is_some() })
}

/// Which files a document may use without asking.
struct Scope<'a> { m: &'a dyn Machine, dir: &'a str, root: &'a str, work: String, open: bool, seen: std::sync::Mutex<std::collections::HashSet<String>> }

impl Scope<'_> {
    /// Fails if one of the files exists and belongs neither to the document nor to TeX.
    async fn check(&self, files: impl Iterator<Item = &str>) -> Result<(), Refusal> {
        if self.open { return Ok(()); }
        let (m, dir, root) = (self.m, self.dir, self.root);
        let mut out = Vec::new();
        let mut look = Vec::new();
        for f in files {
            if f.contains("://") { out.push(f.to_owned()); continue; }
            let f = f.replace('\\', "/");
            let p = normalize(&if f.starts_with('/') || f.contains(":/") { f } else { join(dir, &f) });
            if is_within(&p, &self.work) || !is_within(&p, root) && installed(&p) { continue; }
            // Each once, not again in every pass.
            if self.seen.lock().unwrap().insert(p.clone()) { look.push(p); }
        }
        if look.is_empty() && out.is_empty() { return Ok(()); }
        let real = m.canonicalize(root).await.unwrap_or_else(|_| root.into());
        let real = &real;
        let found = look.into_iter().map(|p| async move {
            // A link inside the folder is no way out of it either.
            let mut at = None;
            for e in ["", ".tex", ".pdf", ".png", ".jpg"] { if let Ok(r) = m.canonicalize(&format!("{p}{e}")).await { at = Some(r); break; } }
            let at = at?;
            if belongs(&p, root, dir) && (at == p || belongs(&at, root, dir) || belongs(&at, real, real)) { return None; }
            // Folders are looked up along the way. Some servers name even what does not exist.
            m.stat(&at).await.is_ok_and(|s| s.kind != Kind::Dir).then_some(p)
        });
        out.extend(futures::stream::iter(found).buffered(32).filter_map(|x| async { x }).collect::<Vec<_>>().await);
        out.sort();
        out.truncate(5);
        if out.is_empty() { Ok(()) } else { Err(Refusal::Outside(out)) }
    }
}

/// Whether a path is part of a TeX installation or a font.
fn installed(p: &str) -> bool {
    ["/usr/", "/opt/", "/nix/", "/gnu/", "/Library/", "/System/", "/run/current-system/", "/etc/fonts/"].iter().any(|d| p.starts_with(d)) || p == "/dev/null"
        || p.split('/').any(|c| c.starts_with("texmf") || c.starts_with(".texlive") || matches!(c, "texlive" | ".TinyTeX" | "TinyTeX" | "MiKTeX" | ".fonts" | "Fonts"))
        || p.contains("/.local/share/fonts/")
}

/// Whether a path is part of the document's folder. Hidden files are not,
/// unless the document is hidden itself: they hold settings and secrets.
fn belongs(p: &str, root: &str, dir: &str) -> bool {
    let base = if is_within(p, dir) { dir } else { root };
    is_within(p, base) && !relative(p, base).split('/').any(|c| c.starts_with('.'))
}

fn hash(x: &impl Hash) -> u64 { let mut h = std::hash::DefaultHasher::new(); x.hash(&mut h); h.finish() }

/// Creates the folders between `base` and the file `to`. Whether any was new.
async fn make_dirs(m: &dyn Machine, base: &str, to: &str) -> FsResult<bool> {
    let (mut at, mut new) = (base.to_owned(), false);
    let Some(dir) = parent(to).filter(|d| is_within(d, base)) else { return Ok(false) };
    for part in relative(dir, base).split('/').filter(|p| !p.is_empty()) {
        at = join(&at, part);
        match m.mkdir(&at).await { Ok(()) => new = true, Err(FsError::Exists) => {} Err(e) => return Err(e) }
    }
    Ok(new)
}

/// What a pass wrote for the next one. A change means that another is needed.
#[derive(Default)]
struct Generated { hash: u64, aux: String, bcf: Option<String>, index: Option<Vec<u8>> }

async fn generated(m: &dyn Machine, file: &impl Fn(&str) -> String) -> Generated {
    let read = |e: &'static str| async move { m.read(&file(e), MAX_TEXT).await.ok() };
    let (aux, toc, lof, lot, out, bcf, index) = tokio::join!(read("aux"), read("toc"), read("lof"), read("lot"), read("out"), read("bcf"), read("idx"));
    let hash = hash(&(&aux, &toc, &lof, &lot, &out));
    let text = |b: Option<Vec<u8>>| b.map(|b| String::from_utf8_lossy(&b).into_owned());
    Generated { hash, aux: text(aux).unwrap_or_default(), bcf: text(bcf), index }
}

/// Runs BibTeX or Biber if citations or their sources changed.
#[allow(clippy::too_many_arguments)]
async fn bibliography(w: &mut Workdir, run: &Runner, have: &[String], g: &Generated, scope: &Scope<'_>, src: &str, out: &str, job: &str, notes: &mut Vec<Problem>) -> Result<bool, Refusal> {
    static CITES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(?:citation|bibdata|bibstyle)\{([^}]*)\}").unwrap());
    static DATA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\bibdata\{([^}]*)\}").unwrap());
    static NESTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\@input\{([^}]*)\}").unwrap());
    static SOURCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<bcf:datasource[^>]*>([^<]+)<").unwrap());
    let m = w.machine.clone();
    let (program, sources, cited) = if let Some(b) = &g.bcf {
        ("biber", SOURCE.captures_iter(b).map(|c| c[1].to_owned()).collect::<Vec<_>>(), b.clone())
    } else if let Some(d) = DATA.captures(&g.aux) {
        let mut all = g.aux.clone();
        for c in NESTED.captures_iter(&g.aux) { if normalize(&c[1]) == c[1] && !c[1].starts_with(['/', '.']) && let Ok(b) = m.read(&join(out, &c[1]), MAX_TEXT).await { all += &String::from_utf8_lossy(&b); } }
        ("bibtex", d[1].split(',').map(|s| format!("{}.bib", s.trim().trim_end_matches(".bib"))).collect(), CITES.find_iter(&all).map(|x| x.as_str()).collect())
    } else { return Ok(false) };
    let (mut key, dir, names) = (vec![(cited, 0, 0)], scope.dir, sources.clone());
    for s in sources {
        for d in [src, dir] { if let Ok(x) = m.stat(&if s.starts_with('/') { s.clone() } else { join(d, &s) }).await { key.push((s.clone(), x.mtime, x.size)); break; } }
    }
    if hash(&key) == w.bibliography { return Ok(false); }
    scope.check(names.iter().map(String::as_str)).await?;
    w.bibliography = hash(&key);
    if !have.iter().any(|t| t == program) {
        notes.push(Problem::general(format!("{program} is not installed on this machine; the bibliography is missing.")));
        return Ok(false);
    }
    let sep = if m.id().is_windows() { ";" } else { ":" };
    let places = format!("{src}{sep}{dir}{sep}");
    let args = if program == "biber" { vec!["--noconf".into(), "--quiet".into(), format!("--input-directory={dir}"), job.to_owned()] } else { vec!["-terse".into(), job.to_owned()] };
    let (_, said) = run.run(Job::program(program, args).dir(out).env("BIBINPUTS", &*places).env("BSTINPUTS", places).env("openout_any", "p")).await?;
    // A missing entry shows up as an undefined citation; this is for the rest.
    for l in said.lines().filter(|l| l.contains("couldn't open") || l.starts_with("ERROR") || l.contains("error message")).take(5) { notes.push(Problem::general(format!("{program}: {}", l.trim()))); }
    Ok(true)
}

/// Errors and useful warnings from a TeX log.
fn problems(log: &str, dir: &str, src: &str, main: &str) -> Vec<Problem> {
    static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^((?:[A-Za-z]:)?[^:\n]+\.[A-Za-z]+):(\d+): (.+)$").unwrap());
    static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^l\.(\d+) ?(.*)").unwrap());
    static WARN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:LaTeX|Package \S+) Warning: ((?:Reference|Citation|Label|File|There were).+?)(?: on input line (\d+))?\.?$").unwrap());
    static MISSING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"File `([^']+)\.(sty|cls)' not found").unwrap());
    let real = |p: &str| {
        let p = normalize(&if p.starts_with('/') || p.contains(":/") { p.to_owned() } else { join(dir, p) });
        if is_within(&p, src) { join(dir, relative(&p, src)) } else { p }
    };
    let mut v: Vec<Problem> = Vec::new();
    let lines: Vec<&str> = log.lines().collect();
    for (i, l) in lines.iter().enumerate() {
        let l = l.trim_end();
        let mut e = if let Some(c) = AT.captures(l) { Problem { at: Some((real(&c[1]), c[2].parse().ok())), text: c[3].to_owned(), error: true } }
            else if let Some(t) = l.strip_prefix("! ") { Problem { at: None, text: t.to_owned(), error: true } }
            else if let Some(c) = WARN.captures(l) { Problem { at: c.get(2).map(|n| (main.to_owned(), n.as_str().parse().ok())), text: c[1].to_owned(), error: false } }
            else { continue };
        if e.error {
            if e.text.starts_with(" ==> Fatal") || e.text.starts_with("Emergency stop") || e.text.starts_with("==> Fatal") { if v.iter().any(|p| p.error) { continue; } e.text = "TeX stopped here and could not continue".into(); }
            // The offending source follows a few lines later.
            let context = lines[i + 1..].iter().take(12).find_map(|l| LINE.captures(l));
            if let Some(c) = context {
                if e.at.is_none() { e.at = Some((main.to_owned(), c[1].parse().ok())); }
                let near = c[2].trim();
                if e.text.contains("Undefined control sequence") && let Some(k) = near.rfind('\\') { e.text = format!("Undefined command {}", &near[k..]); }
            }
            if let Some(c) = MISSING.captures(&e.text) { e.text = format!("The LaTeX package “{}” is not installed on this machine. Install it with the system's package manager or “tlmgr install {}”.", &c[1], &c[1]); }
            else if e.text.contains("fontspec Error") && log.contains("requires either XeTeX or") { e.text = "This document needs XeLaTeX or LuaLaTeX. Add “% !TeX program = xelatex” as its first line.".into(); }
            else if e.text.contains("shell-escape") || e.text.contains("shell escape") { e.text += ". Previews may not run other programs; use a build system for this document."; }
        }
        if !v.contains(&e) { v.push(e); }
        if v.len() >= 200 { break; }
    }
    v.sort_by_key(|p| !p.error);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::LocalMachine;

    #[tokio::test]
    async fn finds_the_main_document() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| crate::path::from_native(&d.path().join(s));
        std::fs::create_dir_all(p("book/chapters/deep")).unwrap();
        for (f, t) in [("book/main.tex", "% \\input{chapters/unused}\n\\documentclass{book}\n\\input{parts}"), ("book/parts.tex", "\\include{chapters/one}\n\\import{chapters/deep/}{two}"),
            ("book/other.tex", "\\documentclass{article}"), ("book/chapters/one.tex", "One"), ("book/chapters/deep/two.tex", "Two"),
            ("book/chapters/magic.tex", "% !TeX root = ../other\nx"), ("lonely.tex", "x")] { std::fs::write(p(f), t).unwrap(); }
        let m = LocalMachine::default();
        let (none, top) = (Unsaved::new(), p(""));
        let find = |f: &str| { let (m, f, none, top) = (&m, p(f), &none, top.trim_end_matches('/').to_owned()); async move { main_document(m, &f, none, &top).await } };
        assert_eq!(find("book/main.tex").await, p("book/main.tex"));
        assert_eq!(find("book/chapters/one.tex").await, p("book/main.tex"));
        assert_eq!(find("book/chapters/deep/two.tex").await, p("book/main.tex"));
        assert_eq!(find("book/chapters/magic.tex").await, p("book/other.tex"));
        assert_eq!(find("lonely.tex").await, p("lonely.tex"));
        // Text that is not saved yet counts.
        let edited = Unsaved::from([(p("book/other.tex"), "\\documentclass{article}\\input{chapters/new}".to_owned()), (p("book/chapters/new.tex"), "x".into())]);
        assert_eq!(main_document(&m, &p("book/chapters/new.tex"), &edited, &top).await, p("book/other.tex"));
    }

    #[test]
    #[cfg(unix)]
    fn only_old_folders_of_ours_are_swept() {
        let d = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(5 * 86400);
        for (n, aged) in [("relay-latex-0123456789abcdef", true), ("relay-latex-1123456789abcdef", false), ("relay-latex-notes", true), ("other", true)] {
            std::fs::create_dir(d.path().join(n)).unwrap();
            if aged { std::fs::File::open(d.path().join(n)).unwrap().set_modified(old).unwrap(); }
        }
        sweep(d.path());
        let mut left: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["other", "relay-latex-1123456789abcdef", "relay-latex-notes"]);
    }

    #[test]
    fn engines_and_commands() {
        assert_eq!(wanted_engine("% !TEX TS-program = xelatex\n\\documentclass{article}"), TexEngine::Xe);
        assert_eq!(wanted_engine("\\usepackage{amsmath,fontspec}"), TexEngine::Xe);
        assert_eq!(wanted_engine("%\\usepackage{fontspec}\n\\usepackage[x]{graphicx}"), TexEngine::Pdf);
        assert_eq!(wanted_engine("\\directlua{x}"), TexEngine::Lua);
        assert_eq!(Job::program("x", ["$(d)"]).dir("/it's").env("A", "b c").to_sh(), "cd '/it'\\''s' || exit 127; export A='b c'; exec x '$(d)'");
        assert!(belongs("/p/a/b.tex", "/p", "/p/a") && belongs("/p/x.tex", "/p", "/p/a") && !belongs("/p/.env", "/p", "/p/a") && !belongs("/q", "/p", "/p") && belongs("/h/.w/t/x", "/h/.w/t", "/h/.w/t"));
    }

    #[test]
    fn logs_become_problems() {
        let log = "(/t/src/main.tex\n/t/src/ch/a.tex:12: Undefined control sequence.\nl.12 some \\foo\n             bar\n./x.tex:3: LaTeX Error: File `tikzcats.sty' not found.\n\nLaTeX Warning: Reference `fig:x' on page 1 undefined on input line 7.\n\n! Emergency stop.\n<*> x\n!  ==> Fatal error occurred, no output PDF file produced!";
        let p = problems(log, "/doc", "/t/src", "/doc/main.tex");
        assert_eq!(p.len(), 3, "{p:#?}");
        assert_eq!((p[0].at.clone(), p[0].text.as_str()), (Some(("/doc/ch/a.tex".into(), Some(12))), "Undefined command \\foo"));
        assert!(p[1].text.contains("“tikzcats” is not installed") && p[1].at == Some(("/doc/x.tex".into(), Some(3))));
        assert_eq!((p[2].error, p[2].at.clone()), (false, Some(("/doc/main.tex".into(), Some(7)))));
    }
}
