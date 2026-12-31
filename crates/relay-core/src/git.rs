//! Git, always run on the machine that hosts the repository.
//!
//! Git runs programs that a repository's own configuration names, for example
//! to find changed files. What Relay does by itself, only because a file or
//! folder was opened, must never do that: see `quiet`. Commands the user asks
//! for run like in a terminal, once `programs` has been shown and agreed to.

use crate::machine::{FsError, FsResult, Job, Machine};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileStatus { Ignored, Modified, Added, Deleted, Untracked, Conflict }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoStatus {
    /// Absolute path of the work tree.
    pub root: String,
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    /// By absolute path. Directories are listed only when wholly untracked.
    pub files: HashMap<String, FileStatus>,
}

impl RepoStatus {
    /// Status of a file, or the most notable one below a directory.
    pub fn of(&self, path: &str, dir: bool) -> Option<FileStatus> {
        if let Some(s) = self.files.get(path) { return Some(*s); }
        if dir {
            return self.files.iter().filter(|(p, _)| crate::path::is_within(p, path)).map(|(_, s)| match s {
                FileStatus::Conflict => FileStatus::Conflict,
                _ => FileStatus::Modified,
            }).max();
        }
        // Inside an untracked directory.
        let mut p = crate::path::parent(path);
        while let Some(d) = p.filter(|d| d.len() > self.root.len()) {
            if self.files.get(d) == Some(&FileStatus::Untracked) { return Some(FileStatus::Untracked); }
            p = crate::path::parent(d);
        }
        None
    }
}

/// `git` in `dir`, unable to run anything a repository could bring along.
/// `more` holds further settings, from `Own`.
fn quiet(dir: &str, more: &[String], args: &[&str]) -> Job {
    let mut v: Vec<String> = ["-C", dir, "--no-pager"].map(String::from).into();
    for c in [
        "core.fsmonitor=false", "core.hooksPath=/dev/null", "core.quotePath=off",
        // A folder inside a repository that looks like a repository of its own
        // can be part of an ordinary clone, configuration included.
        "safe.bareRepository=explicit",
        "log.showSignature=false", "diff.external=", "status.submoduleSummary=false",
    ].into_iter().map(String::from).chain(more.iter().cloned()) { v.extend(["-c".into(), c]); }
    v.extend(args.iter().map(|a| a.to_string()));
    Job::program("git", v)
        // Status polling must not disturb a command the user is running.
        .env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0")
        // Missing objects would be fetched, with programs the configuration names.
        .env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "none")
        .limit(64 << 20)
}

/// What a repository's own configuration says: settings and their values.
struct Own { all: Vec<(String, String)> }

impl Own {
    /// `None` if it cannot be read.
    async fn read(m: &dyn Machine, dir: &str) -> FsResult<Option<Self>> {
        let list = |scope: &'static str| async move {
            let o = m.exec(&quiet(dir, &[], &["config", scope, "--includes", "--null", "--list"])).await?;
            Ok::<_, FsError>(o.ok().then(|| o.text().split('\0').filter(|n| !n.is_empty()).map(|n| { let (k, v) = n.split_once('\n').unwrap_or((n, "")); (k.to_owned(), v.to_owned()) }).collect::<Vec<_>>()))
        };
        let Some(mut all) = list("--local").await? else { return Ok(None) };
        if all.iter().any(|n| n.0 == "extensions.worktreeconfig") {
            match list("--worktree").await? { Some(n) => all.extend(n), None => return Ok(None) }
        }
        Ok(Some(Self { all }))
    }
    /// Settings that turn off the filters of this repository, which `status`
    /// runs over files that may have changed. Those the user has set up for all
    /// repositories, such as Git LFS, stay. `None` if one cannot be named safely.
    fn without_filters(&self) -> Option<Vec<String>> {
        let mut filters: Vec<&str> = self.all.iter().filter_map(|n| Some(n.0.strip_prefix("filter.")?.rsplit_once('.')?.0)).collect();
        // Git LFS itself runs what is configured here.
        if self.all.iter().any(|n| n.0.starts_with("lfs.extension.")) { filters.push("lfs"); }
        filters.sort();
        filters.dedup();
        // `-c` ends the name at the first equals sign.
        if filters.iter().any(|f| f.contains(['=', '\n'])) { return None; }
        Some(filters.iter().flat_map(|f| [format!("filter.{f}.clean="), format!("filter.{f}.process="), format!("filter.{f}.required=false")]).collect())
    }
}

/// Whether Git would look for a part of the repository around `dir` on another
/// computer. On Windows that alone signs in there, so Relay does not ask Git
/// about such a repository by itself. Folders in the network are the user's choice.
async fn calls_out(m: &dyn Machine, dir: &str) -> bool {
    if !m.id().is_windows() || crate::path::is_network(dir) { return false; }
    let dir = std::path::PathBuf::from(dir);
    tokio::task::spawn_blocking(move || dir.ancestors().map(|d| d.join(".git")).find(|g| g.symlink_metadata().is_ok()).is_some_and(|g| elsewhere(&g))).await.unwrap_or(true)
}
#[cfg(not(any(windows, test)))]
fn elsewhere(_: &std::path::Path) -> bool { false }
/// The same for a `.git`, which is a folder or a file with the place of one.
#[cfg(any(windows, test))]
fn elsewhere(git: &std::path::Path) -> bool {
    use crate::{local::calls_out, path::is_network};
    let text = |p: &std::path::Path| std::fs::metadata(p).ok().filter(|m| m.len() < 1 << 20).and_then(|_| std::fs::read(p).ok()).map(|b| String::from_utf8_lossy(&b).into_owned());
    // `None` if it leads away, or to a drive only in Git's own way of writing.
    let lead = |from: &std::path::Path, to: &str| (!is_network(to)).then(|| from.join(to.trim())).filter(|p| !calls_out(p));
    if calls_out(git) { return true; }
    let mut at = git.to_path_buf();
    if git.is_file() {
        let Some(t) = text(git) else { return true };
        let Some(to) = lead(git.parent().unwrap_or(git), t.trim_start().strip_prefix("gitdir:").unwrap_or("")) else { return true };
        at = to;
    }
    let mut dirs = vec![at.clone()];
    if at.join("commondir").symlink_metadata().is_ok() {
        if calls_out(&at.join("commondir")) { return true; }
        let Some(to) = text(&at.join("commondir")).and_then(|t| lead(&at, &t)) else { return true };
        dirs.push(to);
    }
    dirs.iter().any(|d| {
        let links = |d: &std::path::Path| std::fs::read_dir(d).is_ok_and(|mut l| l.any(|e| e.is_ok_and(|e| calls_out(&e.path()))));
        if links(d) || links(&d.join("objects")) || links(&d.join("objects/info")) || links(&d.join("info")) { return true; }
        text(&d.join("objects/info/alternates")).is_some_and(|t| t.lines().any(|l| is_network(l.trim_matches('"'))))
            || ["config", "config.worktree"].iter().any(|c| text(&d.join(c)).is_some_and(|t| config_leads_away(&t)))
    })
}
/// Whether settings name a place on another computer that Git looks at even for
/// a status, which the address of a remote is not. Included files count as one.
#[cfg(any(windows, test))]
fn config_leads_away(t: &str) -> bool {
    let t = t.replace("\\\r\n", "").replace("\\\n", "").replace('"', "").to_lowercase();
    t.contains("[include") || t.lines().any(|l| l.match_indices('=').any(|(i, _)| {
        let key = l[..i].trim_end().rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).next().unwrap_or("");
        crate::path::is_network(&l[i + 1..]) && !matches!(key, "url" | "pushurl")
    }))
}

/// `Ok(None)` when `dir` is not in a repository or Git is not installed.
pub async fn status(m: &dyn Machine, dir: &str) -> FsResult<Option<RepoStatus>> {
    if calls_out(m, dir).await { return Ok(None); }
    let find = quiet(dir, &[], &["rev-parse", "--show-toplevel", "--git-dir"]);
    let (found, own) = tokio::join!(m.exec(&find), Own::read(m, dir));
    let found = match found { Ok(o) if o.ok() => o.text(), Err(FsError::Disconnected) => return Err(FsError::Disconnected), _ => return Ok(None) };
    let mut l = found.lines();
    let (Some(root), Some(at)) = (l.next(), l.next()) else { return Ok(None) };
    // Older versions of Git do not know `safe.bareRepository`.
    let usual = at.replace('\\', "/").split('/').any(|p| p == ".git");
    if !usual && m.stat(&crate::path::join(root, ".git")).await.is_err() { return Ok(None); }
    let Some(more) = own?.and_then(|o| o.without_filters()) else { return Ok(None) };
    // Changes inside submodules are left out: finding them runs Git there, with
    // the configuration of each. They have a status of their own when opened.
    let out = m.exec(&quiet(dir, &more, &["status", "--porcelain=v2", "--branch", "-z", "--ignore-submodules=dirty"])).await?;
    Ok(out.ok().then(|| parse_status(root, &out.text())))
}

fn parse_status(root: &str, text: &str) -> RepoStatus {
    let mut r = RepoStatus { root: root.into(), ..Default::default() };
    let mut it = text.split('\0');
    while let Some(l) = it.next() {
        let (kind, rest) = l.split_once(' ').unwrap_or((l, ""));
        let path_at = |n: usize| rest.splitn(n + 1, ' ').nth(n).unwrap_or("");
        let mut put = |p: &str, s| { r.files.insert(crate::path::join(root, p.trim_end_matches('/')), s); };
        match kind {
            "#" => {
                if let Some(b) = rest.strip_prefix("branch.head ") { r.branch = b.into(); }
                if let Some(ab) = rest.strip_prefix("branch.ab ") {
                    let mut n = ab.split(' ').filter_map(|x| x[1..].parse().ok());
                    (r.ahead, r.behind) = (n.next().unwrap_or(0), n.next().unwrap_or(0));
                }
            }
            "1" | "2" => {
                let xy = &rest[..2.min(rest.len())];
                let s = if xy.contains('D') { FileStatus::Deleted } else if xy.starts_with('A') { FileStatus::Added } else { FileStatus::Modified };
                put(path_at(if kind == "1" { 7 } else { 8 }), s);
                if kind == "2" { it.next(); } // original path of a rename
            }
            "u" => put(path_at(9), FileStatus::Conflict),
            "?" => put(rest, FileStatus::Untracked),
            _ => {}
        }
    }
    r
}

/// The committed (or staged, if any) version of a file, for gutter marks.
/// `None` when it is not tracked.
pub async fn index_version(m: &dyn Machine, path: &str) -> FsResult<Option<Vec<u8>>> {
    let dir = crate::path::parent(path).unwrap_or("/");
    if calls_out(m, dir).await { return Ok(None); }
    let spec = format!("HEAD:./{}", crate::path::name(path));
    // Unlike `show`, this passes the content on without any conversion.
    let out = m.exec(&quiet(dir, &[], &["cat-file", "blob", &spec])).await?;
    Ok(out.ok().then_some(out.stdout))
}

/// Runs a Git command that only reads and shows its output.
pub async fn read(m: &dyn Machine, dir: &str, args: &[&str]) -> FsResult<String> {
    let mut a = vec![args[0]];
    if matches!(args[0], "log" | "show") { a.extend(["--no-ext-diff", "--no-textconv", "--no-show-signature"]); }
    a.extend(&args[1..]);
    said(m.exec(&quiet(dir, &[], &a)).await?)
}

/// Runs a Git command the user chose and returns its output.
pub async fn run(m: &dyn Machine, dir: &str, args: &[&str]) -> FsResult<String> {
    let mut a = vec!["-C", dir, "-c", "safe.bareRepository=explicit"];
    a.extend(args);
    // Never wait for credentials on a terminal that does not exist.
    said(m.exec(&Job::program("git", a).env("GIT_TERMINAL_PROMPT", "0").time(std::time::Duration::from_secs(1800))).await?)
}

fn said(o: crate::machine::ExecOutput) -> FsResult<String> {
    if o.ok() { return Ok(o.text()); }
    let t = [o.err_text(), o.text().trim().to_owned()].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n");
    Err(FsError::Other(if t.is_empty() { "Git failed".into() } else { t }))
}

/// Something that a repository makes Git run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// What to show. Values are left out, as they can contain secrets.
    pub name: String,
    /// The same with a hash of its content: consent is given to exactly this.
    pub id: String,
}

/// Nothing that was agreed to is ever equal to it.
fn unknown() -> String { format!("unknown {:016x}", rand::random::<u64>()) }

/// The root of the repository `dir` is in, and the programs that commands like
/// `commit` or `pull` would run there because the repository says so.
pub async fn programs(m: &dyn Machine, dir: &str) -> FsResult<(String, Vec<Program>)> { inspect(m, dir, 0).await }

async fn inspect(m: &dyn Machine, dir: &str, depth: usize) -> FsResult<(String, Vec<Program>)> {
    let find = quiet(dir, &[], &["rev-parse", "--show-toplevel", "--git-common-dir"]);
    let (found, own) = tokio::join!(m.exec(&find), Own::read(m, dir));
    let found = said(found?)?;
    let mut l = found.lines();
    let (root, common) = (l.next().unwrap_or(dir).to_owned(), l.next().unwrap_or(".git").replace('\\', "/"));
    let Some(own) = own? else { return Err(FsError::Other("the configuration of this repository cannot be read".into())) };
    let absolute = |p: &str, from: &str| if p.starts_with('/') || p.contains(":/") { p.to_owned() } else { crate::path::normalize(&crate::path::join(from, p)) };

    // Each setting with all of its values, and with the files of the
    // repository that these name.
    let mut settings: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (k, v) in own.all.iter().filter(|n| runs(&n.0)) { settings.entry(k).or_default().push(v); }
    let mut all = Vec::new();
    for (k, values) in &settings {
        let mut h = Sha256::new();
        for v in values {
            h.update(v.as_bytes());
            h.update([0]);
            for w in v.split_whitespace().take(8).map(|w| w.trim_matches(['"', '\''])).filter(|w| w.contains('/') && !w.contains("://")) {
                let p = absolute(w, &root);
                if crate::path::is_within(&p, &root) { h.update(content(m, &p).await?.unwrap_or_default().as_bytes()); }
            }
        }
        all.push((format!("setting {k}"), format!("{:x}", h.finalize())));
    }

    let mut folders = vec![crate::path::join(&absolute(&common, dir), "hooks")];
    if let Some(p) = settings.get("core.hookspath").and_then(|v| v.last()) {
        folders.push(match p.strip_prefix("~/") { Some(r) => crate::path::join(&m.home().await?, r), None => absolute(p, &root) });
    }
    for hooks in folders {
        let list = match m.list(&hooks).await { Ok(l) => l, Err(FsError::NotFound) => vec![], Err(e) => return Err(e) };
        // Without the examples that Git puts there itself.
        for (i, e) in list.into_iter().filter(|e| e.kind != crate::machine::Kind::Dir && !e.name.ends_with(".sample")).enumerate() {
            let c = if i < 100 { content(m, &crate::path::join(&hooks, &e.name)).await? } else { None };
            all.push((format!("hook {}", e.name), c.unwrap_or_else(unknown)));
        }
    }
    if let Some(c) = submodules(m, &root, depth).await? { all.push(("submodules, which have settings and hooks of their own".into(), c)); }
    let mut v: Vec<Program> = all.into_iter().map(|(name, content)| Program { id: format!("{name} = {content}"), name }).collect();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v.dedup();
    Ok((root, v))
}

/// The hash of a file that a program may be in. `None` if it cannot be told.
async fn content(m: &dyn Machine, path: &str) -> FsResult<Option<String>> {
    match m.stat(path).await {
        Ok(s) if s.kind != crate::machine::Kind::File => return Ok(Some("folder".into())),
        Err(FsError::NotFound) => return Ok(Some("missing".into())),
        Err(FsError::Disconnected) => return Err(FsError::Disconnected),
        _ => {}
    }
    match m.read(path, 8 << 20).await {
        Ok(b) => Ok(Some(format!("{:x}", Sha256::digest(b)))),
        Err(FsError::Disconnected) => Err(FsError::Disconnected),
        Err(_) => Ok(None),
    }
}

/// What the submodules that Git may enter would run, as one hash.
async fn submodules(m: &dyn Machine, root: &str, depth: usize) -> FsResult<Option<String>> {
    let list = match m.exec(&quiet(root, &[], &["ls-files", "--stage", "-z"])).await { Err(FsError::Disconnected) => return Err(FsError::Disconnected), Err(_) => return Ok(Some(unknown())), Ok(o) if !o.ok() => return Ok(Some(unknown())), Ok(o) => o.text() };
    let mut h = Sha256::new();
    let mut any = false;
    for (i, l) in list.split('\0').filter(|l| l.starts_with("160000 ")).enumerate() {
        let Some((_, p)) = l.split_once('\t') else { continue };
        let at = crate::path::join(root, p);
        // One that is not there has nothing to run.
        if m.stat(&crate::path::join(&at, ".git")).await.is_err() { continue; }
        any = true;
        if i >= 40 || depth >= 3 { return Ok(Some(unknown())); }
        match Box::pin(inspect(m, &at, depth + 1)).await {
            Ok((_, v)) => for x in [p.to_owned()].into_iter().chain(v.into_iter().map(|p| p.id)) { h.update(x.as_bytes()); h.update([0]); },
            Err(FsError::Disconnected) => return Err(FsError::Disconnected),
            Err(_) => return Ok(Some(unknown())),
        }
    }
    Ok(any.then(|| format!("{:x}", h.finalize())))
}

/// Whether a setting can make Git run a program, or lets another one do so.
fn runs(n: &str) -> bool {
    let (section, key) = (n.split('.').next().unwrap_or(""), n.rsplit('.').next().unwrap_or(""));
    match section {
        "core" => matches!(key, "fsmonitor" | "hookspath" | "sshcommand" | "gitproxy" | "askpass" | "editor" | "pager" | "alternaterefscommand"),
        "filter" | "include" | "includeif" | "credential" | "protocol" | "hook" => true,
        "diff" => matches!(key, "external" | "command" | "textconv"),
        "merge" => key == "driver",
        "gpg" => matches!(key, "program" | "defaultkeycommand"),
        "remote" => matches!(key, "uploadpack" | "receivepack" | "vcs" | "proxy"),
        "submodule" => key == "update",
        "lfs" => n.starts_with("lfs.extension.") || n.starts_with("lfs.customtransfer.") || key == "standalonetransferagent",
        "sequence" => key == "editor",
        "gc" => key == "recentobjectshook",
        "pager" | "trailer" | "interactive" | "man" | "browser" => true,
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineMark { Added, Modified, DeletedAbove }

/// A changed region: lines of the current text and what they replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GutterHunk {
    pub lines: std::ops::Range<usize>,
    pub original: String,
}

impl GutterHunk {
    pub fn mark(&self) -> LineMark {
        if self.lines.is_empty() { LineMark::DeletedAbove } else if self.original.is_empty() { LineMark::Added } else { LineMark::Modified }
    }
}

pub fn hunks(original: &str, current: &str) -> Vec<GutterHunk> {
    let (a, b) = (crate::merge::lines(original), crate::merge::lines(current));
    crate::merge::diff(&a, &b).into_iter().map(|h| GutterHunk { original: a[h.base].concat(), lines: h.new }).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn repositories_that_lead_to_another_computer() {
        let d = tempfile::tempdir().unwrap();
        let git = d.path().join(".git");
        std::fs::create_dir_all(git.join("objects/info")).unwrap();
        let with = |file: &str, text: &str| { std::fs::write(git.join(file), text).unwrap(); let r = elsewhere(&git); std::fs::remove_file(git.join(file)).unwrap(); r };
        for c in ["[core]\n\tworktree = //host/x\n", "[core] worktree=\\\\\\\\host\\\\x", "[core]\nexcludesFile = \"//host/x\"", "[core]\nattributesFile = \"\"//host/x", "[core]\nworktree = \\\n//host/x",
            "[core]\nworktree = /\\\n/host/x", "[include]\npath = more", "[includeIf \"gitdir:x\"]\npath = more"] { assert!(with("config", c), "{c}"); }
        assert!(!with("config", "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = //host/share/x.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n[remote \"b\"]\nurl = https://example.org/x.git\n"));
        assert!(with("commondir", "//host/x\n") && !with("commondir", "../other\n"));
        assert!(with("objects/info/alternates", "/srv/objects\n//host/objects\n") && !with("objects/info/alternates", "/srv/objects\n"));
        let at = d.path().join("w/.git");
        std::fs::create_dir(d.path().join("w")).unwrap();
        for (t, away) in [("gitdir: //host/x\n", true), ("gitdir: ../.git\n", false)] { std::fs::write(&at, t).unwrap(); assert_eq!(elsewhere(&at), away, "{t}"); }
        #[cfg(unix)]
        { std::os::unix::fs::symlink("//host/index", git.join("index")).unwrap(); assert!(elsewhere(&git)); }
    }

    #[tokio::test]
    async fn real_repository() {
        let d = tempfile::tempdir().unwrap();
        let p = std::fs::canonicalize(d.path()).unwrap();
        let dir = p.to_str().unwrap();
        let m = crate::local::LocalMachine::default();
        assert_eq!(status(&m, dir).await.unwrap(), None);
        let sh = format!("cd {dir} && git init -qb trunk && git config user.email a@b && git config user.name n && \
            mkdir s && printf 'a\\nb\\n' > 's/é x' && echo d > gone && git add . && git commit -qm i && \
            printf 'a\\nB\\nc\\n' > 's/é x' && rm gone && mkdir new && touch new/f && touch add && git add add");
        assert!(m.exec(&Job::script(sh)).await.unwrap().ok());
        let s = status(&m, dir).await.unwrap().unwrap();
        assert_eq!(s.branch, "trunk");
        let of = |f: &str, dir_| s.of(&format!("{dir}/{f}"), dir_);
        assert_eq!(of("s/é x", false), Some(FileStatus::Modified));
        assert_eq!(of("s", true), Some(FileStatus::Modified));
        assert_eq!(of("gone", false), Some(FileStatus::Deleted));
        assert_eq!(of("add", false), Some(FileStatus::Added));
        assert_eq!(of("new/f", false), Some(FileStatus::Untracked));
        let f = format!("{dir}/s/é x");
        let old = index_version(&m, &f).await.unwrap().unwrap();
        assert_eq!(old, b"a\nb\n");
        assert_eq!(index_version(&m, &format!("{dir}/new/f")).await.unwrap(), None);
        let h = hunks("a\nb\n", "a\nB\nc\n");
        assert_eq!((h.len(), h[0].lines.clone(), h[0].mark()), (1, 1..3, LineMark::Modified));
    }

    /// Runs `sh` in a new folder with a Git that ignores the developer's settings.
    fn sh(dir: &std::path::Path, script: &str) {
        let o = std::process::Command::new("sh").arg("-ec").arg(script).current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null").env("GIT_AUTHOR_NAME", "a").env("GIT_AUTHOR_EMAIL", "a@b").env("GIT_COMMITTER_NAME", "a").env("GIT_COMMITTER_EMAIL", "a@b").output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    /// Everything Relay does with Git by itself or to show something.
    async fn look(dir: &str, file: &str) {
        let m = crate::local::LocalMachine::default();
        let _ = status(&m, dir).await;
        let _ = index_version(&m, file).await;
        for a in [&["log", "-p", "-n", "3"][..], &["branch", "--format=%(refname:short)"], &["show", "--stat", "-p", "HEAD"], &["ls-files", "-co", "--exclude-standard"]] { let _ = read(&m, dir, a).await; }
        let _ = programs(&m, dir).await;
    }

    #[tokio::test]
    async fn opening_a_repository_runs_nothing_from_it() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        sh(&root, r#"git init -q r; cd r; echo a > f; echo b > g; git add f g; git commit -qm one; echo '* diff=d filter=x' > .git/info/attributes; echo '* filter=y' > .gitattributes
            printf '#!/bin/sh\necho "$0" >> "%s/ran"\ncat\n' "$PWD/.." > ../evil; chmod +x ../evil; e=$PWD/../evil
            git config core.fsmonitor "$e"; git config core.hooksPath ../hooks; mkdir ../hooks
            for h in post-index-change pre-commit fsmonitor-watchman; do cp ../evil ../hooks/$h; cp ../evil .git/hooks/$h; done
            for f in x y; do for k in clean smudge process; do git config filter.$f.$k "$e"; done; git config filter.$f.required true; done
            for k in diff.external diff.d.command diff.d.textconv core.pager pager.log pager.status core.sshCommand core.askPass gpg.program credential.helper core.alternateRefsCommand; do git config $k "$e"; done
            git config log.showSignature true; git config uploadpack.packObjectsHook "$e"
            touch -t 200101010000 f; echo changed >> g; echo new > h"#);
        let r = root.join("r");
        let dir = r.to_str().unwrap();
        look(dir, &format!("{dir}/g")).await;
        assert!(!root.join("ran").exists(), "ran {}", std::fs::read_to_string(root.join("ran")).unwrap());
        // It still tells what changed, and whom one would have to trust.
        let m = crate::local::LocalMachine::default();
        let s = status(&m, dir).await.unwrap().unwrap();
        assert_eq!((s.of(&format!("{dir}/g"), false), s.of(&format!("{dir}/h"), false)), (Some(FileStatus::Modified), Some(FileStatus::Untracked)));
        assert_eq!(index_version(&m, &format!("{dir}/g")).await.unwrap().unwrap(), b"b\n");
        let p = programs(&m, dir).await.unwrap();
        assert_eq!(p.0, dir);
        for x in ["hook pre-commit", "setting core.fsmonitor", "setting filter.x.clean", "setting core.hookspath"] { assert!(p.1.iter().any(|y| y.name == x), "{x} in {:?}", p.1); }
        // The same settings by way of another file, or of a second work tree.
        sh(&r, "mv .git/config ../cfg; git init -q; git config include.path ../../cfg");
        look(dir, &format!("{dir}/g")).await;
        sh(&r, "git config --unset include.path; git config extensions.worktreeConfig true; cp ../cfg .git/config.worktree");
        look(dir, &format!("{dir}/g")).await;
        // A name that `-c` would cut short.
        sh(&r, "rm .git/config.worktree; git config --unset extensions.worktreeConfig; git config 'filter.a=b.clean' ../evil; echo '* filter=a=b' > .git/info/attributes");
        look(dir, &format!("{dir}/g")).await;
        assert!(!root.join("ran").exists(), "ran {}", std::fs::read_to_string(root.join("ran")).unwrap());
    }

    #[tokio::test]
    async fn a_clone_cannot_bring_its_own_configuration() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        // Ordinary files, which together look like a bare repository.
        sh(&root, r#"git init -q src; cd src; mkdir -p docs/objects/a docs/refs/heads; echo hi > docs/readme.md; touch docs/objects/a/x docs/refs/heads/x
            echo 'ref: refs/heads/main' > docs/HEAD; printf '[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n\tfsmonitor = "touch %s/ran; false"\n' "$PWD/.." > docs/config
            git add -A; git commit -qm one; cd ..; git clone -q src clone"#);
        let docs = root.join("clone/docs");
        look(docs.to_str().unwrap(), docs.join("readme.md").to_str().unwrap()).await;
        let m = crate::local::LocalMachine::default();
        let _ = run(&m, docs.to_str().unwrap(), &["status"]).await;
        let _ = crate::search::list_files(&m, docs.to_str().unwrap(), &[], 9).await;
        assert!(!root.join("ran").exists());
    }

    #[tokio::test]
    async fn submodules_and_missing_objects_run_nothing() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        sh(&root, r#"git init -q sub; cd sub; echo a > f; git add f; git commit -qm one; cd ..; git init -q r; cd r
            git -c protocol.file.allow=always submodule --quiet add "$PWD/../sub" s; echo x > gone; git add gone; git commit -qm one
            cd s; git config core.fsmonitor "touch $PWD/../../ran; false"; git config filter.z.clean "touch $PWD/../../ran; cat"; echo '* filter=z' > "$(git rev-parse --git-dir)/info/attributes" 2>/dev/null || { mkdir -p "$(git rev-parse --git-dir)/info"; echo '* filter=z' > "$(git rev-parse --git-dir)/info/attributes"; }
            touch -t 200101010000 f; cd ..
            git config core.repositoryformatversion 1; git config extensions.partialClone origin; git config remote.origin.promisor true; git config protocol.ext.allow always
            git config remote.origin.url "ext::sh -c touch% $PWD/../ran"; b=$(git rev-parse HEAD:gone); rm -f .git/objects/$(echo $b | cut -c1-2)/$(echo $b | cut -c3-)"#);
        let r = root.join("r");
        look(r.to_str().unwrap(), r.join("gone").to_str().unwrap()).await;
        assert!(!root.join("ran").exists());
        let m = crate::local::LocalMachine::default();
        assert!(status(&m, r.to_str().unwrap()).await.unwrap().is_some());
        // Commands do enter submodules, so these count among what has to be trusted.
        let names = |p: (String, Vec<Program>)| p.1.into_iter().map(|p| p.name).collect::<Vec<_>>().join("\n");
        assert!(names(programs(&m, r.to_str().unwrap()).await.unwrap()).contains("submodules"));
        sh(&root, "mv r/s gone; cp gone/f sub/.git/hooks/pre-commit.exe; git -C sub config gc.recentObjectsHook x");
        assert!(!names(programs(&m, r.to_str().unwrap()).await.unwrap()).contains("submodules"));
        assert_eq!(names(programs(&m, root.join("sub").to_str().unwrap()).await.unwrap()), "hook pre-commit.exe\nsetting gc.recentobjectshook");
    }

    #[tokio::test]
    async fn consent_covers_exactly_what_was_there() {
        let d = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(d.path()).unwrap();
        sh(&root, r#"git init -q sub; cd sub; echo a > f; git add f; git commit -qm one; cd ..; git init -q r; cd r
            git -c protocol.file.allow=always submodule --quiet add "$PWD/../sub" s; git commit -qm one
            git config core.sshCommand 'ssh -v'; git config filter.x.clean './tool.sh --clean'; echo one > tool.sh
            mkdir .husky; echo one > .husky/pre-push; git config core.hooksPath .husky; echo one > .git/hooks/pre-commit"#);
        let r = root.join("r");
        let ids = async || programs(&crate::local::LocalMachine::default(), r.to_str().unwrap()).await.unwrap().1.into_iter().map(|p| p.id).collect::<std::collections::BTreeSet<_>>();
        let mut before = ids().await;
        assert_eq!(before, ids().await, "nothing changes by itself");
        // The names stay the same all the time.
        for (what, change) in [("a value", "git config core.sshCommand 'ssh -o ProxyCommand=x'"), ("a hook", "echo two > .git/hooks/pre-commit"), ("a hook elsewhere", "echo two > .husky/pre-push"),
            ("a program in the repository", "echo two > tool.sh"), ("a setting of a submodule", "git -C s config core.fsmonitor x"), ("its value", "git -C s config core.fsmonitor y"), ("one more value", "git config --add core.sshCommand z")] {
            sh(&r, change);
            let now = ids().await;
            assert_eq!(now.difference(&before).count(), 1, "{what}");
            before = now;
        }
        // Secrets in the configuration are shown and kept by nobody.
        sh(&r, "git config credential.https://x.helper '!echo password=hunter2'");
        assert!(!format!("{:?}", programs(&crate::local::LocalMachine::default(), r.to_str().unwrap()).await.unwrap()).contains("hunter2"));
    }
}
