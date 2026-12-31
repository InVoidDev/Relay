//! Finding files and text across machines.

use crate::machine::*;
use crate::path::{join, sh_quote};
use regex::{Regex, RegexBuilder};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Searches one root, reporting hits in batches.
pub async fn grep(
    m: Arc<dyn Machine>, root: String, q: Query, exclude: Vec<String>, stop: Arc<AtomicBool>,
    mut found: impl FnMut(Vec<Hit>) + Send + 'static,
) -> Result<(), String> {
    let re = q.compile()?;
    let id = m.id().clone();
    if id.is_local() {
        return tokio::task::spawn_blocking(move || {
            for e in walk(&root, exclude) {
                if stop.load(Ordering::Relaxed) { break; }
                if !e.file_type().is_some_and(|t| t.is_file()) || e.metadata().map_or(true, |m| m.len() > MAX_FILE) { continue; }
                let Ok(b) = std::fs::read(e.path()) else { continue };
                if b[..b.len().min(4096)].contains(&0) { continue; }
                let l = Location::local(crate::path::from_native(e.path()));
                let hits = scan(&re, &l, &String::from_utf8_lossy(&b));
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
    // BusyBox grep lacks -I and --exclude-dir.
    let script = format!(
        "if grep -I --exclude-dir=x x /dev/null >/dev/null 2>&1; [ $? -le 1 ]; then \
         grep -rnIF{flags}{ex} -e {p} . 2>/dev/null; else grep -rnF{flags} -e {p} . 2>/dev/null; fi | cut -c1-2000 | head -n 200000"
    );
    let root2 = root.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move { m.spawn(&Job::script(script).dir(root2), tx, cancelled).await });
    let (mut rest, mut count) = (Vec::new(), 0);
    while let Some(ev) = rx.recv().await {
        // The script limits both, but only an honest server keeps to that.
        if stop.load(Ordering::Relaxed) || count > 400_000 || rest.len() > 1 << 20 { let _ = cancel.send(true); break; }
        let ProcEvent::Output(b) = ev else { continue };
        rest.extend(b);
        let Some(n) = rest.iter().rposition(|b| *b == b'\n') else { continue };
        let tail = rest.split_off(n + 1);
        let block = std::mem::replace(&mut rest, tail);
        let hits: Vec<Hit> = String::from_utf8_lossy(&block).lines().filter_map(|l| {
            let mut f = l.splitn(3, ':');
            let (path, line, text) = (f.next()?, f.next()?.parse::<usize>().ok()?, f.next()?);
            re.is_match(text).then(|| Hit {
                location: Location::new(id.clone(), join(&root, path.strip_prefix("./").unwrap_or(path))),
                line: line - 1, text: clip(text),
            })
        }).collect();
        count += hits.len();
        if !hits.is_empty() { found(hits); }
    }
    drop(rx);
    task.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
}

fn clip(s: &str) -> String {
    s.trim_end_matches('\r').chars().take(MAX_LINE).collect()
}

fn scan(re: &Regex, l: &Location, text: &str) -> Vec<Hit> {
    text.lines().enumerate().filter(|(_, t)| re.is_match(t))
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

#[cfg(all(test, unix))]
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
        let root = d.path().to_str().unwrap().to_owned();
        let ex = vec!["target".to_owned()];
        let m: Arc<dyn Machine> = Arc::new(crate::local::LocalMachine::default());
        assert_eq!(list_files(&*m, &root, &ex, 99).await.unwrap().len(), 2);
        let out = Arc::new(std::sync::Mutex::new(vec![]));
        let o = out.clone();
        let q = Query { text: "needle".into(), ..Default::default() };
        grep(m, root, q, ex, Default::default(), move |h| o.lock().unwrap().extend(h)).await.unwrap();
        let out = out.lock().unwrap();
        assert_eq!((out.len(), out[0].line, out[0].text.as_str()), (1, 1, "Needle here"));
    }
}
