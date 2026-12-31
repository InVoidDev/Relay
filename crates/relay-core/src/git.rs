//! Git, always run on the machine that hosts the repository.

use crate::machine::{FsError, FsResult, Machine};
use crate::path::sh_quote;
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

/// `git` in `dir`, without optional locks so that status polling never
/// disturbs a command the user is running.
fn git(dir: &str, args: &str) -> String {
    format!("GIT_OPTIONAL_LOCKS=0 git -C {} {args}", sh_quote(dir))
}

/// `Ok(None)` when `dir` is not in a repository or Git is not installed.
pub async fn status(m: &dyn Machine, dir: &str) -> FsResult<Option<RepoStatus>> {
    let script = format!("{} && {}", git(dir, "rev-parse --show-toplevel"), git(dir, "status --porcelain=v2 --branch -z"));
    let out = m.exec(&script).await?;
    if !out.ok() { return Ok(None); }
    let text = out.text();
    let Some((root, rest)) = text.split_once('\n') else { return Ok(None) };
    Ok(Some(parse_status(root, rest)))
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
    let spec = format!("HEAD:./{}", crate::path::name(path));
    let out = m.exec(&git(dir, &format!("show {}", sh_quote(&spec)))).await?;
    Ok(out.ok().then_some(out.stdout))
}

/// Runs a user-chosen Git command and returns its combined output.
pub async fn run(m: &dyn Machine, dir: &str, args: &[&str]) -> FsResult<String> {
    let args: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    // Never wait for credentials on a terminal that does not exist.
    let out = m.exec(&format!("GIT_TERMINAL_PROMPT=0 git -C {} {} 2>&1", sh_quote(dir), args.join(" "))).await?;
    if out.ok() { Ok(out.text()) } else { Err(FsError::Other(out.text().trim().to_owned())) }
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
        assert!(m.exec(&sh).await.unwrap().ok());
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
}
