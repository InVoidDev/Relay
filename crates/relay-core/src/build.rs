//! Build systems. Commands always run on the machine that holds the file.

use crate::machine::{Location, Machine};
use crate::path::{join, parent, sh_quote};
use serde::{Deserialize, Serialize};

/// Variables in `cmd` and `dir`: `$file`, `$file_path`, `$file_name`,
/// `$file_base_name`, `$folder`. In `cmd` they are quoted automatically.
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub name: String,
    pub dir: String,
    pub script: String,
    pub display: String,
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
        out.push(plan(b, &file.path, &folder));
    }
    out
}

pub fn plan(b: &BuildSystem, file: &str, folder: &str) -> Plan {
    let name = crate::path::name(file);
    let base = name.rsplit_once('.').map_or(name, |x| x.0);
    let expand = |s: &str, q: &dyn Fn(&str) -> String| {
        // Longest names first, since one is a prefix of another.
        s.replace("$file_base_name", &q(base)).replace("$file_name", &q(name))
            .replace("$file_path", &q(parent(file).unwrap_or("/"))).replace("$folder", &q(folder)).replace("$file", &q(file))
    };
    let dir = if b.dir.is_empty() { folder.to_owned() } else {
        let d = expand(&b.dir, &|s| s.to_owned());
        if d.starts_with('/') || d.contains(":/") { d } else { join(folder, &d) }
    };
    let quote = |s: &str| if cfg!(windows) && s.contains(":/") { format!("\"{s}\"") } else { sh_quote(s) };
    let cmd = expand(&b.cmd, &quote);
    let script = if dir.contains(":/") { format!("cd /d {} && {cmd}", quote(&dir)) } else { format!("cd {} && {{ {cmd}\n}}", quote(&dir)) };
    Plan { name: b.name.clone(), script, display: cmd, dir }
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
        let o = m.exec(&c[1].script).await.unwrap();
        assert_eq!((o.code, o.text().trim()), (Some(3), "ran it's.py"));
        let c = candidates(&m, &Location::local("/x/compose.yml"), &[]).await;
        assert!(c[0].name.starts_with("Docker Compose"));
    }
}
