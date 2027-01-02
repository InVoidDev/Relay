//! Build systems. Commands always run on the machine that holds the file.

use crate::machine::{Job, Location, Machine};
use crate::path::{join, parent, sh_quote};
use serde::{Deserialize, Serialize};

/// Variables in `cmd` and `dir`: `$file`, `$file_path`, `$file_name`,
/// `$file_base_name`, `$folder`. In `cmd` they need no quotes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuildSystem {
    pub name: String,
    pub cmd: String,
    /// Empty for the marker's directory, or else the file's.
    pub dir: String,
    /// Applies to these file extensions; empty for any.
    pub extensions: Vec<String>,
    /// Applies when this file exists in a parent directory.
    pub marker: String,
}

pub fn builtin() -> Vec<BuildSystem> {
    let lang = |name: &str, ext: &str, cmd: &str| BuildSystem {
        name: name.into(), cmd: cmd.into(), extensions: ext.split(' ').map(String::from).collect(), ..Default::default()
    };
    let proj = |name: &str, marker: &str, ext: &str, cmd: &str| BuildSystem {
        name: name.into(), cmd: cmd.into(), marker: marker.into(),
        extensions: ext.split(' ').filter(|e| !e.is_empty()).map(String::from).collect(), ..Default::default()
    };
    vec![
        proj("Cargo Run", "Cargo.toml", "rs toml", "cargo run"),
        proj("Cargo Build", "Cargo.toml", "rs toml", "cargo build"),
        proj("Cargo Test", "Cargo.toml", "rs toml", "cargo test"),
        proj("Go Run", "go.mod", "go", "go run $file_path"),
        proj("Go Test", "go.mod", "go", "go test ./..."),
        lang("Python", "py", "if command -v python3 >/dev/null 2>&1; then python3 -u $file; else python -u $file; fi"),
        lang("Node.js", "js mjs cjs", "node $file"),
        lang("TypeScript (tsx)", "ts tsx", "npx tsx $file"),
        lang("Shell Script", "sh bash", "bash $file"),
        lang("Fish", "fish", "fish $file"),
        lang("Ruby", "rb", "ruby $file"),
        lang("PHP", "php", "php $file"),
        lang("Perl", "pl", "perl $file"),
        lang("Lua", "lua", "lua $file"),
        lang("Rust (single file)", "rs", "t=$(mktemp) && rustc -o \"$t\" $file && \"$t\"; s=$?; rm -f \"$t\"; exit $s"),
        lang("Go (single file)", "go", "go run $file"),
        lang("C (gcc)", "c", "t=$(mktemp) && cc -Wall -o \"$t\" $file && \"$t\"; s=$?; rm -f \"$t\"; exit $s"),
        lang("C++ (g++)", "cpp cc cxx", "t=$(mktemp) && c++ -std=c++17 -Wall -o \"$t\" $file && \"$t\"; s=$?; rm -f \"$t\"; exit $s"),
        lang("Java", "java", "java $file"),
        proj("npm start", "package.json", "js ts tsx jsx json", "npm start"),
        proj("npm run build", "package.json", "js ts tsx jsx json", "npm run build"),
        proj("Make", "Makefile", "", "make"),
    ].into_iter()
        .chain(["compose.yml", "compose.yaml", "docker-compose.yml", "docker-compose.yaml"].map(|f| BuildSystem {
            name: format!("Docker Compose Up ({f})"), cmd: "docker compose -f $file up -d".into(), marker: format!("={f}"), ..Default::default()
        }))
        .collect()
}

/// How long something took, exact enough for what is over at once.
pub fn duration(d: std::time::Duration) -> String {
    match d.as_millis() { 0 => "less than 1 ms".into(), n @ 1..1000 => format!("{n} ms"), _ => format!("{:.1} s", d.as_secs_f32()) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub dir: String,
    pub job: Job,
    pub display: String,
}

const VARIABLES: [&str; 5] = ["file", "file_path", "file_name", "file_base_name", "folder"];

/// Splits text at the first variable: what comes before, its index, the rest.
fn variable(s: &str) -> Option<(&str, usize, &str)> {
    for (i, _) in s.match_indices('$') {
        let rest = &s[i + 1..];
        // `${file}` is the same, so that text may follow at once.
        let braces = rest.starts_with('{');
        let name = if braces { &rest[1..] } else { rest };
        // Longest names first, since one is a prefix of another.
        let mut all: Vec<usize> = (0..VARIABLES.len()).collect();
        all.sort_by_key(|v| std::cmp::Reverse(VARIABLES[*v].len()));
        for v in all {
            let Some(after) = name.strip_prefix(VARIABLES[v]) else { continue };
            let after = if braces { let Some(a) = after.strip_prefix('}') else { continue }; a } else { after };
            return Some((&s[..i], v, after));
        }
    }
    None
}

/// Puts values in place of variables, in one pass: a value is never searched
/// for variables itself.
fn fill(mut s: &str, value: impl Fn(usize) -> String) -> String {
    let mut out = String::new();
    while let Some((before, v, after)) = variable(s) { out += before; out += &value(v); s = after; }
    out + s
}

/// The command as a script in which variables stay variables. Their values
/// come from the environment, so no file name is ever read as part of it.
fn script(cmd: &str, windows: bool) -> String {
    let (mut out, mut rest) = (String::new(), cmd);
    // Where a single-quoted part began, and whether a double-quoted one is open.
    let (mut single, mut double) = (None::<usize>, false);
    loop {
        let (before, found) = match variable(rest) { Some((b, v, after)) => (b, Some((v, after))), None => (rest, None) };
        let at = cmd.len() - rest.len();
        let mut c = before.char_indices();
        let mut escaped = false;
        while let Some((i, x)) = c.next() {
            match x {
                '\\' if !windows && single.is_none() => { escaped = c.next().is_none(); }
                '\'' if !windows && !double => single = if single.is_some() { None } else { Some(at + i + 1) },
                '"' if single.is_none() => double = !double,
                _ => {}
            }
        }
        out += before;
        let Some((v, after)) = found else { return out };
        let name = VARIABLES[v];
        // Quotes around one word are only quotes. A longer text is often meant
        // for a second shell, which then finds the variable itself.
        let word = single.is_some_and(|i| {
            let part = cmd[i..].split('\'').next().unwrap_or("");
            fill(part, |_| String::new()).bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:=,+@-".contains(&b))
        });
        out += &match (windows, single.is_some(), double) {
            _ if escaped => format!("${name}"),
            (true, _, false) => format!("\"%RELAY_{}%\"", name.to_uppercase()),
            (true, _, true) => format!("%RELAY_{}%", name.to_uppercase()),
            (_, true, _) if word => format!("'\"${{RELAY_{}}}\"'", name.to_uppercase()),
            (_, true, _) => format!("${{RELAY_{}}}", name.to_uppercase()),
            (_, _, true) => format!("${{RELAY_{}}}", name.to_uppercase()),
            _ => format!("\"${{RELAY_{}}}\"", name.to_uppercase()),
        };
        rest = after;
    }
}

/// Build systems for a file, best first. User-defined ones take precedence.
pub async fn candidates(m: &dyn Machine, file: &Location, user: &[BuildSystem]) -> Vec<Plan> {
    let ext = crate::path::extension(&file.path);
    let mut names = std::collections::HashMap::<String, Vec<String>>::new();
    let mut out = Vec::new();
    for b in user.iter().chain(&builtin()) {
        if !b.extensions.is_empty() && !b.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)) { continue; }
        let mut folder = parent(&file.path).unwrap_or("/").to_owned();
        if let Some(name) = b.marker.strip_prefix('=') {
            // The file itself must have this name.
            if file.name() != name { continue; }
        } else if !b.marker.is_empty() {
            let mut dir = Some(folder.as_str());
            let mut found = None;
            while let Some(d) = dir {
                if !names.contains_key(d) {
                    let l = m.list(d).await.unwrap_or_default();
                    names.insert(d.to_owned(), l.into_iter().map(|e| e.name).collect());
                }
                if names[d].contains(&b.marker) { found = Some(d.to_owned()); break; }
                dir = parent(d);
            }
            match found { Some(f) => folder = f, None => continue }
        }
        out.push(plan(b, &file.path, &folder, file.machine.is_windows()));
    }
    out
}

pub fn plan(b: &BuildSystem, file: &str, folder: &str, windows: bool) -> Plan {
    let name = crate::path::name(file);
    let base = name.rsplit_once('.').map_or(name, |x| x.0);
    let values = [file, parent(file).unwrap_or("/"), name, base, folder];
    let dir = if b.dir.is_empty() { folder.to_owned() } else {
        let d = fill(&b.dir, |v| values[v].to_owned());
        if d.starts_with('/') || d.contains(":/") { d } else { join(folder, &d) }
    };
    let shown = |v: usize| if windows { format!("\"{}\"", values[v]) } else { sh_quote(values[v]) };
    let mut job = Job::script(script(&b.cmd, windows)).dir(dir.clone());
    for (k, v) in VARIABLES.iter().zip(values) { job = job.env(format!("RELAY_{}", k.to_uppercase()), v); }
    Plan { name: b.name.clone(), job, display: fill(&b.cmd, shown), dir }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn picks_project_then_language() {
        let d = tempfile::tempdir().unwrap();
        let p = |s: &str| d.path().join(s).to_str().unwrap().to_owned();
        std::fs::create_dir_all(p("proj/src")).unwrap();
        std::fs::write(p("proj/Cargo.toml"), "").unwrap();
        std::fs::write(p("proj/src/main.rs"), "").unwrap();
        std::fs::write(p("it's.py"), "import sys; print('ran', sys.argv[0][-7:]); sys.exit(3)").unwrap();
        let m = crate::local::LocalMachine::default();
        let c = candidates(&m, &Location::local(p("proj/src/main.rs")), &[]).await;
        assert_eq!((c[0].name.as_str(), c[0].dir.clone()), ("Cargo Run", p("proj")));
        let user = BuildSystem { name: "Mine".into(), cmd: "echo $file_base_name".into(), extensions: vec!["py".into()], ..Default::default() };
        let c = candidates(&m, &Location::local(p("it's.py")), &[user]).await;
        assert_eq!(c[0].display, "echo 'it'\\''s'");
        let o = m.exec(&c[1].job).await.unwrap();
        assert_eq!((o.code, o.text().trim()), (Some(3), "ran it's.py"));
        let c = candidates(&m, &Location::local("/x/compose.yml"), &[]).await;
        assert!(c[0].name.starts_with("Docker Compose"));
    }

    #[tokio::test]
    async fn names_never_become_commands() {
        let m = crate::local::LocalMachine::default();
        let d = tempfile::tempdir().unwrap();
        let evil = ["$file;touch ran;#", "$(touch ran)", "`touch ran`", "\"; touch ran; \"", "'; touch ran; '", "$folder$file_name", "a\nb; touch ran", "${file}", "$RELAY_FILE", "-rf", "%PATH%", " * ", "\\"];
        for e in evil {
            let dir = d.path().join(e);
            std::fs::create_dir(&dir).unwrap();
            let file = dir.join(format!("{e}.x"));
            std::fs::write(&file, "").unwrap();
            let file = file.to_str().unwrap();
            // However the command quotes its variables, also for a second shell.
            for cmd in ["printf %s $file", "printf %s \"$file\"", "printf %s ${file}", "printf %s \"${file}\"", "printf %s '$file'", "printf %s '$file_path/$file_base_name.x'", "sh -c 'printf %s \"$file\"'", "printf %s $file_path/$file_name", "printf %s \"$folder/$file_base_name.x\"", "echo 'it'\\''s' >/dev/null; printf %s $file"] {
                let b = BuildSystem { cmd: cmd.into(), ..Default::default() };
                let o = m.exec(&plan(&b, file, dir.to_str().unwrap(), false).job).await.unwrap();
                assert_eq!((o.code, o.text().as_str()), (Some(0), file), "{cmd} with {e:?}: {}", o.err_text());
                assert!(!dir.join("ran").exists(), "{cmd} with {e:?}");
            }
            // Where one shell writes the text of another, nothing is run by the first.
            for cmd in ["echo '$file'", "echo \\$file", "cat <<X\n$file\nX"] {
                m.exec(&plan(&BuildSystem { cmd: cmd.into(), ..Default::default() }, file, dir.to_str().unwrap(), false).job).await.unwrap();
                assert!(!dir.join("ran").exists(), "{cmd} with {e:?}");
            }
        }
    }

    #[test]
    fn short_runs_are_told_in_milliseconds() {
        let f = |us| duration(std::time::Duration::from_micros(us));
        assert_eq!([f(300), f(1_000), f(42_900), f(999_999), f(1_000_000), f(61_250_000)], ["less than 1 ms", "1 ms", "42 ms", "999 ms", "1.0 s", "61.2 s"]);
    }

    #[test]
    fn commands_for_windows() {
        let p = plan(&BuildSystem { cmd: "node $file && echo \"$file_name x\"".into(), ..Default::default() }, "C:/a&calc/%CMDCMDLINE:~-1%.js", "C:/a&calc", true);
        assert_eq!(p.job.what, crate::machine::What::Script("node \"%RELAY_FILE%\" && echo \"%RELAY_FILE_NAME% x\"".into()));
        assert!(p.job.env.contains(&("RELAY_FILE".into(), "C:/a&calc/%CMDCMDLINE:~-1%.js".into())) && p.job.dir.as_deref() == Some("C:/a&calc"));
    }
}
