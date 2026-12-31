//! Path helpers.
//!
//! Every path in Relay is a `/`-separated string, whichever machine it lives
//! on. Windows accepts forward slashes, so local paths are normalised on entry
//! and the same code can handle local and remote trees.

/// Converts a native local path into Relay's representation.
pub fn from_native(p: &std::path::Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        let s = s.replace('\\', "/");
        s.strip_prefix("//?/").map(str::to_owned).unwrap_or(s)
    } else {
        s.into_owned()
    }
}

pub fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

pub fn name(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return p;
    }
    t.rsplit('/').next().unwrap_or(t)
}

pub fn parent(p: &str) -> Option<&str> {
    let t = p.trim_end_matches('/');
    let i = t.rfind('/')?;
    Some(if i == 0 {
        "/"
    } else if t[..i].ends_with(':') {
        &t[..=i] // C:/
    } else {
        &t[..i]
    })
}

pub fn extension(p: &str) -> &str {
    let n = name(p);
    match n.rfind('.') {
        Some(i) if i > 0 => &n[i + 1..],
        _ => "",
    }
}

/// True when `p` is `root` or lies underneath it.
pub fn is_within(p: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    p == root || (p.starts_with(root) && p.as_bytes().get(root.len()) == Some(&b'/'))
}

pub fn relative<'a>(p: &'a str, root: &str) -> &'a str {
    if is_within(p, root) {
        p[root.trim_end_matches('/').len()..].trim_start_matches('/')
    } else {
        p
    }
}

/// Resolves `.` and `..` lexically.
pub fn normalize(p: &str) -> String {
    let absolute = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != ".." && !l.ends_with(':')) {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let s = out.join("/");
    if absolute { format!("/{s}") } else { s }
}

/// A file name must be a single, non-special path component.
pub fn is_valid_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains(['/', '\0'])
        && !(cfg!(windows) && n.contains(['\\', ':', '*', '?', '"', '<', '>', '|']))
}

/// Quotes `s` as one word for POSIX shells and fish.
///
/// fish treats backslashes specially inside single quotes, so they are emitted
/// outside of them, where every shell agrees on their meaning.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+=:,@%".contains(&b)) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("'\\''"),
            '\\' => out.push_str("'\\\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components() {
        assert_eq!(parent("/a/b"), Some("/a"));
        assert_eq!(parent("/a"), Some("/"));
        assert_eq!(parent("/"), None);
        assert_eq!(parent("C:/x"), Some("C:/"));
        assert_eq!(name("/a/b/"), "b");
        assert_eq!(extension("/a/.bashrc"), "");
        assert_eq!(extension("x.tar.gz"), "gz");
        assert!(is_within("/a/b", "/a"));
        assert!(!is_within("/ab", "/a"));
        assert!(is_within("/etc", "/"));
        assert_eq!(relative("/a/b/c", "/a"), "b/c");
        assert_eq!(normalize("/a/./b/../c"), "/a/c");
        assert_eq!(normalize("/../a"), "/a");
    }

    #[cfg(unix)]
    #[test]
    fn quoting_survives_a_real_shell() {
        for s in ["", "plain", "it's", "a\\b", "$(id) `id` \"x\" \n!", "é ü", "-n"] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("printf %s {}", sh_quote(s)))
                .output()
                .unwrap();
            assert_eq!(String::from_utf8(out.stdout).unwrap(), if s == "-n" { "-n" } else { s });
        }
    }
}
