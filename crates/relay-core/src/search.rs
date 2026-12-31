//! Finding files and text across machines.

use crate::machine::*;
use crate::path::{join, sh_quote};
use regex::{Regex, RegexBuilder};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub regex: bool,
    pub case: bool,
    pub word: bool,
}

impl Query {
    pub fn compile(&self) -> Result<Regex, String> {
        let p = if self.regex { self.text.clone() } else { regex::escape(&self.text) };
        let p = if self.word { format!(r"\b(?:{p})\b") } else { p };
        RegexBuilder::new(&p).case_insensitive(!self.case).multi_line(true).build().map_err(|e| {
            e.to_string().lines().last().unwrap_or("invalid pattern").trim_start_matches("error: ").to_owned()
        })
    }
    /// Expands `$1` and escapes in regex mode; literal otherwise.
    ///
    /// Takes the captures from the whole text, because a match can depend on
    /// what surrounds it.
    pub fn replacement(&self, found: &regex::Captures, with: &str) -> String {
        if !self.regex { return with.to_owned(); }
        let mut s = String::new();
        found.expand(&with.replace("\\n", "\n").replace("\\t", "\t"), &mut s);
        s
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub location: Location,
    /// Zero-based.
    pub line: usize,
    pub text: String,
}

const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_LINE: usize = 400;
const MAX_PER_FILE: usize = 50_000;

/// Files below `root`, for Quick Open. Respects ignore files where possible.
pub async fn list_files(m: &dyn Machine, root: &str, exclude: &[String], limit: usize) -> FsResult<Vec<String>> {
    if m.id().is_local() {
        let (root, exclude) = (root.to_owned(), exclude.to_vec());
        return tokio::task::spawn_blocking(move || {
            Ok(walk(&root, exclude).filter(|e| e.file_type().is_some_and(|t| t.is_file())).take(limit)
                .map(|e| crate::path::from_native(e.path())).collect())
        }).await.map_err(FsError::other)?;
    }
    // A repository listing is faster and already excludes ignored files.
    let text = match crate::git::read(m, root, &["ls-files", "-co", "--exclude-standard"]).await {
        Ok(t) => t,
        Err(FsError::Disconnected) => return Err(FsError::Disconnected),
        Err(_) => {
            let script = format!("find . {} -type f -print 2>/dev/null | head -n {limit}", prune(exclude));
            m.exec(&Job::script(script).dir(root).limit(64 << 20)).await?.text()
        }
    };
    // A prepared index can name files elsewhere.
    let inside = |l: &&str| l.split('/').all(crate::path::is_component);
    Ok(text.lines().map(|l| l.strip_prefix("./").unwrap_or(l)).filter(inside).take(limit).map(|l| join(root, l)).collect())
}

fn prune(exclude: &[String]) -> String {
    if exclude.is_empty() { return String::new(); }
    let names: Vec<String> = exclude.iter().map(|e| format!("-name {}", sh_quote(e))).collect();
    format!("-type d \\( {} \\) -prune -o", names.join(" -o "))
}

fn walk(root: &str, exclude: Vec<String>) -> impl Iterator<Item = ignore::DirEntry> + use<> {
    ignore::WalkBuilder::new(root).hidden(false).require_git(true)
        .filter_entry(move |e| e.depth() == 0 || !exclude.iter().any(|x| e.file_name() == x.as_str()))
        .build().flatten()
}

/// How many results a search may still report, over all of its machines.
#[derive(Clone)]
pub struct Budget(Arc<AtomicUsize>);
impl Budget {
    pub fn new(n: usize) -> Self { Self(Arc::new(AtomicUsize::new(n))) }
    pub fn spent(&self) -> bool { self.0.load(Ordering::Relaxed) == 0 }
    /// Cuts `v` to what is left, and counts it.
    fn take<T>(&self, v: &mut Vec<T>) {
        let had = self.0.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(v.len()))).unwrap_or(0);
        v.truncate(had);
    }
}

/// Searches one root, reporting hits in batches until `budget` is spent.
pub async fn grep(
    m: Arc<dyn Machine>, root: String, q: Query, exclude: Vec<String>, stop: Arc<AtomicBool>, budget: Budget,
    mut found: impl FnMut(Vec<Hit>) + Send + 'static,
) -> Result<(), String> {
    let re = q.compile()?;
    let id = m.id().clone();
    if id.is_local() {
        return tokio::task::spawn_blocking(move || {
            for e in walk(&root, exclude) {
                if stop.load(Ordering::Relaxed) || budget.spent() { break; }
                if !e.file_type().is_some_and(|t| t.is_file()) || e.metadata().map_or(true, |m| m.len() > MAX_FILE) { continue; }
                let Ok(b) = std::fs::read(e.path()) else { continue };
                if b[..b.len().min(4096)].contains(&0) { continue; }
                let l = Location::local(crate::path::from_native(e.path()));
                let mut hits = scan(&re, &l, &String::from_utf8_lossy(&b));
                budget.take(&mut hits);
                if !hits.is_empty() { found(hits); }
            }
        }).await.map_err(|e| e.to_string());
    }
    // grep's dialect differs from ours. It only preselects lines with a plain
    // literal; matching itself always uses the same engine as local search.
    let literal = (!q.regex).then(|| q.text.lines().next().unwrap_or("").to_owned());
    let pat = literal.unwrap_or_default();
    let flags = if q.case { "" } else { "i" };
    let ex: String = exclude.iter().map(|e| format!(" --exclude-dir={}", sh_quote(e))).collect();
    let p = sh_quote(&pat);
    // A zero ends the name of the file, so that no name can pass for a line.
    // BusyBox knows neither that nor -I and --exclude-dir. There, files whose
    // names would be ambiguous are left out.
    let script = format!(
        "nl='\n'; if grep -I --null --exclude-dir=x x /dev/null >/dev/null 2>&1; [ $? -le 1 ]; then \
         grep -rnIF{flags} --null{ex} -e {p} . 2>/dev/null; else \
         find . {} -type f ! -path '*:*' ! -path \"*$nl*\" -exec grep -nHF{flags} -e {p} {{}} + 2>/dev/null; fi | cut -c1-2000 | head -n 200000", prune(&exclude)
    );
    let root2 = root.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move { m.spawn(&Job::script(script).dir(root2), tx, cancelled).await });
    let mut lines = Records::default();
    while let Some(ev) = rx.recv().await {
        // The script limits both, but only an honest server keeps to that.
        if stop.load(Ordering::Relaxed) || budget.spent() || lines.seen > 400_000 || lines.rest.len() > 1 << 20 { let _ = cancel.send(true); break; }
        let ProcEvent::Output(b) = ev else { continue };
        let mut hits: Vec<Hit> = lines.push(&b).into_iter().filter(|(_, _, text)| re.is_match(text))
            .map(|(path, line, text)| Hit { location: Location::new(id.clone(), join(&root, &path)), line, text: clip(&text) }).collect();
        budget.take(&mut hits);
        if !hits.is_empty() { found(hits); }
    }
    drop(rx);
    let r = task.await.map_err(|e| e.to_string())?;
    // An end that was asked for is none too soon.
    if stop.load(Ordering::Relaxed) || budget.spent() { return Ok(()); }
    r.map_err(|e| e.to_string())
}

/// What `grep` writes, taken apart: `./name`, a zero or a colon, the number of
/// the line, a colon, and the line. All of it may be made up by the server.
#[derive(Default)]
struct Records { rest: Vec<u8>, seen: usize, /** The last line was the first part of a name. */ torn: bool, zero: bool }

impl Records {
    /// Paths relative to the searched folder, zero-based line numbers, and text.
    fn push(&mut self, b: &[u8]) -> Vec<(String, usize, String)> {
        self.rest.extend_from_slice(b);
        let Some(n) = self.rest.iter().rposition(|b| *b == b'\n') else { return vec![] };
        let tail = self.rest.split_off(n + 1);
        let block = std::mem::replace(&mut self.rest, tail);
        block.split(|b| *b == b'\n').filter(|l| !l.is_empty()).filter_map(|l| {
            self.seen += 1;
            let zero = l.iter().position(|b| *b == 0);
            self.zero |= zero.is_some();
            if self.zero && zero.is_none() { self.torn = true; return None; }
            if std::mem::take(&mut self.torn) { return None; }
            let at = zero.or_else(|| l.iter().position(|b| *b == b':'))?;
            let path = std::str::from_utf8(&l[..at]).ok()?.strip_prefix("./")?;
            if !path.split('/').all(crate::path::is_component) { return None; }
            let rest = &l[at + 1..];
            let colon = rest.iter().position(|b| *b == b':')?;
            let line = std::str::from_utf8(&rest[..colon]).ok()?.parse::<usize>().ok()?.checked_sub(1)?;
            Some((path.to_owned(), line, String::from_utf8_lossy(&rest[colon + 1..]).into_owned()))
        }).collect()
    }
}

fn clip(s: &str) -> String {
    s.trim_end_matches('\r').chars().take(MAX_LINE).collect()
}

fn scan(re: &Regex, l: &Location, text: &str) -> Vec<Hit> {
    text.lines().enumerate().filter(|(_, t)| re.is_match(t)).take(MAX_PER_FILE)
        .map(|(line, t)| Hit { location: l.clone(), line, text: clip(t) }).collect()
}

/// Ranks `items` against a fuzzy query, returning indices, best first.
pub fn fuzzy<T: AsRef<str>>(query: &str, items: &[T], limit: usize, paths: bool) -> Vec<usize> {
    use nucleo_matcher::{Config, Matcher, Utf32Str, pattern::{CaseMatching, Normalization, Pattern}};
    if query.trim().is_empty() { return (0..items.len().min(limit)).collect(); }
    let mut m = Matcher::new(if paths { Config::DEFAULT.match_paths() } else { Config::DEFAULT });
    let p = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buf = Vec::new();
    let mut v: Vec<(u32, usize, usize)> = items.iter().enumerate().filter_map(|(i, s)| {
        let s = s.as_ref();
        let mut score = p.score(Utf32Str::new(s, &mut buf), &mut m)?;
        // Matches in the file name count for more than ones in directories.
        if paths && let Some(n) = p.score(Utf32Str::new(crate::path::name(s), &mut buf), &mut m) { score += n * 2; }
        Some((score, s.len(), i))
    }).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    v.into_iter().take(limit).map(|x| x.2).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranking_prefers_file_names() {
        let v = ["src/main/util.rs", "docs/other.md", "src/main.rs"];
        assert_eq!(fuzzy("main", &v, 9, true)[0], 2);
        assert_eq!(fuzzy("smrs", &v, 9, true).len(), 2);
        assert!(fuzzy("zzz", &v, 9, true).is_empty());
    }

    #[test]
    fn replacements() {
        let q = Query { text: r"(\w+)=(\w+)".into(), regex: true, ..Default::default() };
        let re = q.compile().unwrap();
        assert_eq!(q.replacement(&re.captures("a=b").unwrap(), "$2=$1"), "b=a");
        let q = Query { text: "a.b".into(), ..Default::default() };
        assert!(!q.compile().unwrap().is_match("axb"));
        assert_eq!(q.replacement(&q.compile().unwrap().captures("a.b").unwrap(), "$1"), "$1");
        let q = Query { text: r"\B(o+)".into(), regex: true, ..Default::default() };
        assert_eq!(q.replacement(&q.compile().unwrap().captures("foo").unwrap(), "<$1>"), "<oo>");
        assert!(Query { text: "(".into(), regex: true, ..Default::default() }.compile().is_err());
    }

    #[tokio::test]
    async fn local_grep_and_listing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("target")).unwrap();
        std::fs::write(d.path().join("target/x"), "needle").unwrap();
        std::fs::write(d.path().join("a"), "x\nNeedle here\n").unwrap();
        std::fs::write(d.path().join("bin"), "needle\0").unwrap();
        let root = crate::path::from_native(d.path());
        let ex = vec!["target".to_owned()];
        let m: Arc<dyn Machine> = Arc::new(crate::local::LocalMachine::default());
        assert_eq!(list_files(&*m, &root, &ex, 99).await.unwrap().len(), 2);
        let out = Arc::new(std::sync::Mutex::new(vec![]));
        let o = out.clone();
        let q = Query { text: "needle".into(), ..Default::default() };
        grep(m, root, q, ex, Default::default(), Budget::new(99), move |h| o.lock().unwrap().extend(h)).await.unwrap();
        let out = out.lock().unwrap();
        assert_eq!((out.len(), out[0].line, out[0].text.as_str()), (1, 1, "Needle here"));
    }

    /// The script for servers, run here.
    #[cfg(unix)]
    struct Remote(crate::local::LocalMachine, MachineId, &'static str);
    #[cfg(unix)]
    #[async_trait::async_trait]
    impl Machine for Remote {
        fn id(&self) -> &MachineId { &self.1 }
        async fn spawn(&self, j: &Job, out: tokio::sync::mpsc::Sender<ProcEvent>, c: tokio::sync::watch::Receiver<bool>) -> FsResult<()> { self.0.spawn(&j.clone().before(self.2), out, c).await }
        async fn stat(&self, _: &str) -> FsResult<Stat> { unimplemented!() }
        async fn list(&self, _: &str) -> FsResult<Vec<Entry>> { unimplemented!() }
        async fn read(&self, _: &str, _: u64) -> FsResult<Vec<u8>> { unimplemented!() }
        async fn canonicalize(&self, _: &str) -> FsResult<String> { unimplemented!() }
        async fn home(&self) -> FsResult<String> { unimplemented!() }
        async fn create_new(&self, _: &str, _: &[u8], _: Option<u32>) -> FsResult<()> { unimplemented!() }
        async fn write_in_place(&self, _: &str, _: &[u8]) -> FsResult<()> { unimplemented!() }
        async fn rename(&self, _: &str, _: &str) -> FsResult<()> { unimplemented!() }
        async fn replace(&self, _: &str, _: &str) -> FsResult<bool> { unimplemented!() }
        async fn mkdir(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_file(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_dir(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn remove_tree(&self, _: &str) -> FsResult<()> { unimplemented!() }
        async fn open_read(&self, _: &str) -> FsResult<Reader> { unimplemented!() }
        async fn open_write_new(&self, _: &str, _: Option<u32>) -> FsResult<Writer> { unimplemented!() }
        async fn exec(&self, _: &Job) -> FsResult<ExecOutput> { unimplemented!() }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unusual_names_are_found_or_left_out_but_never_mistaken() {
        let d = tempfile::tempdir().unwrap();
        for n in ["plain", "with:7:colon", "a b", "new\nline", "x\n./plain", "é", "sub"] { let _ = std::fs::write(d.path().join(n), if n == "sub" { "" } else { "one\nneedle\n" }); }
        std::fs::create_dir_all(d.path().join("skip")).unwrap();
        std::fs::write(d.path().join("skip/f"), "needle").unwrap();
        let root = d.path().to_str().unwrap().to_owned();
        let go = |before: &'static str| { let root = root.clone(); async move {
            let out = Arc::new(std::sync::Mutex::new(vec![]));
            let o = out.clone();
            grep(Arc::new(Remote(Default::default(), MachineId("r".into()), before)), root.clone(), Query { text: "needle".into(), ..Default::default() }, vec!["skip".into()], Default::default(), Budget::new(99), move |h| o.lock().unwrap().extend(h)).await.unwrap();
            let mut v: Vec<(String, usize)> = out.lock().unwrap().iter().map(|h| (crate::path::relative(&h.location.path, &root).to_owned(), h.line)).collect();
            v.sort();
            v
        } };
        let want = |n: &[&str]| n.iter().map(|n| (n.to_string(), 1)).collect::<Vec<_>>();
        assert_eq!(go("").await, want(&["a b", "plain", "with:7:colon", "é"]));
        // As with BusyBox, whose `grep` refuses such options.
        assert_eq!(go("grep() { case \"$*\" in *--null*) return 2;; esac; command grep \"$@\"; }; ").await, want(&["a b", "plain", "é"]));
    }

    #[test]
    fn records_of_a_hostile_server() {
        let mut r = Records::default();
        assert_eq!(r.push(b"./a\x000:zero\n./a\x001:first\n./a\x0099999999999999999999999:x\n./../up\x001:x\n/etc/passwd\x001:x\n./b//c\x001:x\n./\x001:x\nno\n"), [("a".into(), 0, "first".into())]);
        // The rest of a name with a line break is no name.
        assert_eq!(r.push(b"./etc/x\x003:x\n./ok\x002:y\n./cut"), [("ok".into(), 1, "y".into())]);
        assert_eq!(r.push(b"\x001:z\n"), [("cut".into(), 0, "z".into())]);
        let mut r = Records::default();
        assert_eq!(r.push(b"./a:0:x\n./a:2:b:c\n:::\n::\n./a\n"), [("a".into(), 1, "b:c".into())]);
    }

    #[tokio::test]
    async fn results_are_limited_at_their_source() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5 { std::fs::write(d.path().join(format!("f{i}")), "x\n".repeat(1000)).unwrap(); }
        let (m, budget, n): (Arc<dyn Machine>, _, _) = (Arc::new(crate::local::LocalMachine::default()), Budget::new(2500), Arc::new(AtomicUsize::new(0)));
        // Several searches share it.
        let one = || { let n = n.clone(); grep(m.clone(), crate::path::from_native(d.path()), Query { text: "x".into(), ..Default::default() }, vec![], Default::default(), budget.clone(), move |h| { n.fetch_add(h.len(), Ordering::Relaxed); }) };
        let (a, b) = tokio::join!(one(), one());
        a.unwrap(); b.unwrap();
        assert_eq!((n.load(Ordering::Relaxed), budget.spent()), (2500, true));
    }
}
