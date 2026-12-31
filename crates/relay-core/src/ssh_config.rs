//! Importing hosts from OpenSSH client configuration.

use crate::ssh::{Auth, HostProfile};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Default, Clone)]
struct Block {
    patterns: Vec<String>,
    options: Vec<(String, String)>,
}

fn words(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => if !cur.is_empty() { out.push(std::mem::take(&mut cur)) },
            c => cur.push(c),
        }
    }
    if !cur.is_empty() { out.push(cur) }
    out
}

fn parse(path: &Path, home: &Path, depth: usize, out: &mut Vec<Block>) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let (k, v) = line.split_once(|c: char| c.is_whitespace() || c == '=').unwrap_or((line, ""));
        let (k, v) = (k.to_lowercase(), v.trim_start_matches(|c: char| c.is_whitespace() || c == '='));
        match k.as_str() {
            "host" => out.push(Block { patterns: words(v), options: vec![] }),
            // Conditions cannot be evaluated here, so the block never applies.
            "match" => out.push(Block { patterns: if v.trim() == "all" { vec!["*".into()] } else { vec![] }, options: vec![] }),
            "include" if depth < 8 => for w in words(v) { for f in expand(&w, home) { 
                let resume = out.last().map(|b| b.patterns.clone()).unwrap_or(vec!["*".into()]);
                parse(&f, home, depth + 1, out);
                out.push(Block { patterns: resume, options: vec![] });
            } },
            _ => if let Some(b) = out.last_mut() { b.options.push((k, words(v).join(" "))) },
        }
    }
}

/// Resolves an Include argument, with `*` allowed in the file name.
fn expand(p: &str, home: &Path) -> Vec<PathBuf> {
    let p = match p.strip_prefix("~/") {
        Some(r) => home.join(r),
        None if Path::new(p).is_absolute() => p.into(),
        None => home.join(".ssh").join(p),
    };
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !name.contains('*') { return vec![p]; }
    let mut v: Vec<PathBuf> = p.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten()
        .filter(|e| pattern(&name, &e.file_name().to_string_lossy())).map(|e| e.path()).collect();
    v.sort();
    v
}

fn pattern(p: &str, s: &str) -> bool {
    match (p.chars().next(), s.chars().next()) {
        (None, None) => true,
        (Some('*'), _) => pattern(&p[1..], s) || s.chars().next().is_some_and(|c| pattern(p, &s[c.len_utf8()..])),
        (Some('?'), Some(c)) => pattern(&p[1..], &s[c.len_utf8()..]),
        (Some(a), Some(b)) => a == b && pattern(&p[a.len_utf8()..], &s[b.len_utf8()..]),
        _ => false,
    }
}

fn applies(b: &Block, host: &str) -> bool {
    !b.patterns.iter().any(|p| p.strip_prefix('!').is_some_and(|p| pattern(p, host)))
        && b.patterns.iter().any(|p| pattern(p, host))
}

/// Turns every concrete `Host` alias into a profile. Profile ids are derived
/// from aliases, so importing twice does not create duplicates.
pub fn import(path: &Path, home: &Path) -> Vec<HostProfile> {
    let mut blocks = vec![Block { patterns: vec!["*".into()], options: vec![] }];
    parse(path, home, 0, &mut blocks);
    let mut aliases: Vec<String> = Vec::new();
    for a in blocks.iter().flat_map(|b| &b.patterns) {
        if !a.contains(['*', '?', '!']) && !aliases.contains(a) { aliases.push(a.clone()) }
    }
    let id = |a: &str| format!("ssh-{a}");
    let mut extra: BTreeMap<String, HostProfile> = BTreeMap::new();
    let mut out: Vec<HostProfile> = aliases.iter().map(|alias| {
        // The first value obtained wins, as in OpenSSH.
        let get = |k: &str| blocks.iter().filter(|b| applies(b, alias)).flat_map(|b| &b.options).find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let jump = get("proxyjump").filter(|j| j != "none").map(|j| j.split(',').map(|hop| {
            let hop = hop.trim();
            if aliases.iter().any(|a| a == hop) { return id(hop); }
            let (user, rest) = hop.rsplit_once('@').unwrap_or(("", hop));
            let (host, port) = rest.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse().ok()?))).unwrap_or((rest, 22));
            extra.entry(id(hop)).or_insert_with(|| HostProfile {
                id: id(hop), name: hop.into(), host: host.into(), user: user.into(), port, ..Default::default()
            });
            id(hop)
        }).collect()).unwrap_or_default();
        HostProfile {
            id: id(alias), name: alias.clone(),
            host: get("hostname").map_or(alias.clone(), |h| h.replace("%h", alias)),
            user: get("user").unwrap_or_default(),
            port: get("port").and_then(|p| p.parse().ok()).unwrap_or(22),
            auth: get("identityfile").map_or(Auth::Default, |p| Auth::KeyFile { path: p.replace("%d", &home.to_string_lossy()) }),
            jump,
            ..Default::default()
        }
    }).collect();
    out.extend(extra.into_values());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_like_openssh() {
        let d = tempfile::tempdir().unwrap();
        let ssh = d.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("conf.d")).unwrap();
        std::fs::write(ssh.join("conf.d/a.conf"), "Host casa\n  HostName 10.0.0.5\n").unwrap();
        std::fs::write(ssh.join("config"), "# c\nInclude conf.d/*.conf\nHost dev\n  HostName=dev.example.com\n  User me\n  Port 2222\n  IdentityFile \"~/.ssh/my key\"\n  ProxyJump bastion,ops@edge:2200\nHost bastion\n  HostName b.example.com\nHost *.internal !x.internal\n  User nobody\nMatch user foo\n  Port 9\nHost *\n  User fallback\n").unwrap();
        let v = import(&ssh.join("config"), d.path());
        let g = |n: &str| v.iter().find(|p| p.name == n).unwrap().clone();
        assert_eq!(v.len(), 4);
        let dev = g("dev");
        assert_eq!((dev.host.as_str(), dev.user.as_str(), dev.port), ("dev.example.com", "me", 2222));
        assert_eq!(dev.auth, Auth::KeyFile { path: "~/.ssh/my key".into() });
        assert_eq!(dev.jump, ["ssh-bastion", "ssh-ops@edge:2200"]);
        assert_eq!((g("casa").host.as_str(), g("casa").user.as_str()), ("10.0.0.5", "fallback"));
        assert_eq!((g("ops@edge:2200").host.as_str(), g("ops@edge:2200").port), ("edge", 2200));
    }
}
