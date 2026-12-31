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
        plain(s)
    } else {
        s.into_owned()
    }
}

/// Without the prefix that Windows gives to paths it has looked up.
fn plain(s: String) -> String {
    match s.strip_prefix("//?/") { Some(r) => r.strip_prefix("UNC/").map_or_else(|| r.to_owned(), |r| format!("//{r}")), None => s }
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

/// Whether `n` is the name of one thing in a folder. Whatever a machine lists
/// has to pass this before it becomes part of a path.
pub fn is_component(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains(['/', '\0'])
}

/// Whether something of this name can be created. On Windows some names lead
/// elsewhere: `a\..\b`, `C:x`, `file:stream`, devices like `NUL`, and names
/// whose end is cut off.
pub fn is_valid_name(n: &str, windows: bool) -> bool {
    if !is_component(n) { return false; }
    if !windows { return true; }
    let stem = n.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|d| matches!(d, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"));
    let device = matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered("COM") || numbered("LPT");
    !device && !n.ends_with(['.', ' ']) && !n.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) && !n.contains(|c: char| c < ' ')
}

/// The path that an address in a document means, if it can be one. Windows
/// would take some for a computer in the network, and sign in there: `/\\host/x`.
pub fn from_address(p: &str, windows: bool) -> Option<String> {
    if !windows { return Some(normalize(p)); }
    let p = normalize(p);
    let p = p.trim_start_matches('/');
    let (drive, rest) = p.split_once('/')?;
    let letter = drive.len() == 2 && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic();
    (letter && rest.split('/').all(|c| is_valid_name(c, true))).then(|| p.to_owned())
}

/// Whether Windows would take this for a computer in the network, and sign in
/// there even if it is only looked at.
pub fn is_network(p: &str) -> bool {
    let p = p.trim_start().replace('\\', "/");
    let Some(r) = p.strip_prefix("//").or_else(|| p.strip_prefix("/??/").map(|_| &p[2..])) else { return false };
    // `\\?\C:\x` is a path of this computer.
    let r = r.trim_start_matches("?/");
    !(r.len() < p.len() - 2 && r.as_bytes().get(1) == Some(&b':'))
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
    fn network_paths() {
        for (from, to) in [("//?/C:/x", "C:/x"), ("//?/UNC/host/share/x", "//host/share/x"), ("//host/x", "//host/x"), ("C:/x", "C:/x")] { assert_eq!(plain(from.into()), to); }
        for p in [r"\\host\x", "//host/x", r"\/host\x", r"\\?\UNC\host\x", r"\??\UNC\host\x", r"\\.\UNC\host\x", " //host"] { assert!(is_network(p), "{p}"); }
        for p in [r"C:\x", "/a//b", r"\\?\C:\x", r"\??\C:\x", r"\x", "x//y", ""] { assert!(!is_network(p), "{p}"); }
    }

    #[test]
    fn addresses_stay_on_this_computer() {
        for (p, want) in [("/C:/a/../b/x y.png", Some("C:/b/x y.png")), ("C:/a/x.png", Some("C:/a/x.png")), ("/\\host/share/x.png", None), ("/\\\\host\\share\\x", None), ("//host/share/x", None), ("/host/x", None),
            ("/C:/a/..\\..\\x", None), ("/C:/a/x.png:stream", None), ("/C:/a/NUL", None), ("/C:/../\\\\host/x", None), ("/?/UNC/host/x", None), ("", None)] {
            assert_eq!(from_address(p, true).as_deref(), want, "{p}");
        }
        assert_eq!(from_address("/a/b/../c\\d", false).unwrap(), "/a/c\\d");
    }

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

    #[test]
    fn names() {
        for n in ["", ".", "..", "a/b", "../x", "/x", "a\0"] { assert!(!is_component(n) && !is_valid_name(n, false), "{n:?}"); }
        for n in ["a", "...", "a:b", "a\\b", "-x", " "] { assert!(is_component(n) && is_valid_name(n, false), "{n:?}"); }
        for n in ["..\\x", "C:x", "a:stream", "nul", "NUL.txt", "com1", "Lpt9.a.b", "aux .c", "a.", "a ", "a\u{1}", "x?"] { assert!(!is_valid_name(n, true), "{n:?}"); }
        for n in ["a.txt", ".git", "comb", "com10", "console", "nullable.rs"] { assert!(is_valid_name(n, true), "{n:?}"); }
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
