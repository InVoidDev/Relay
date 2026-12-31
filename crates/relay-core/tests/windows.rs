//! What only a real Windows can show.
#![cfg(windows)]

use relay_core::machine::*;
use relay_core::terminal::{Size, Terminal};
use relay_core::vault::Vault;
use relay_core::{build, git, local::LocalMachine, path, sync};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn at(p: &Path) -> String { path::from_native(p) }
/// The folders in which programs are looked for, with one more in front.
fn search(first: &Path) -> String { format!("{};{}", first.display(), std::env::var("PATH").unwrap()) }

/// `cmd` prefers programs of the folder it is in, which may be a project of someone else.
#[tokio::test]
async fn programs_come_from_the_path_and_never_from_the_project() {
    let d = tempfile::tempdir().unwrap();
    let (project, tools) = (d.path().join("project"), d.path().join("tools"));
    for (p, says) in [(&project, "PROJECT"), (&tools, "PATH")] {
        std::fs::create_dir(p).unwrap();
        for n in ["node.bat", "relay-test-tool.cmd"] { std::fs::write(p.join(n), format!("@echo {says}\r\n")).unwrap(); }
    }
    std::fs::write(project.join("only-here.bat"), "@echo PROJECT\r\n").unwrap();
    std::fs::copy("C:/Windows/System32/hostname.exe", project.join("only-here-too.exe")).unwrap();
    std::fs::write(project.join("a.js"), "").unwrap();
    let m = LocalMachine::default();
    let run = async |j: Job| m.exec(&j.dir(at(&project)).env("PATH", search(&tools))).await;

    let o = run(Job::script("relay-test-tool")).await.unwrap();
    assert_eq!(o.text().trim(), "PATH", "{}", o.err_text());
    let node = build::builtin().into_iter().find(|b| b.name == "Node.js").unwrap();
    let o = run(build::plan(&node, &at(&project.join("a.js")), &at(&project), true).job).await.unwrap();
    assert!(o.text().contains("PATH") && !o.text().contains("PROJECT"), "{} {}", o.text(), o.err_text());
    for n in ["only-here", "only-here-too"] {
        let o = run(Job::script(n)).await.unwrap();
        assert!(!o.ok() && !o.text().contains("PROJECT"), "{n}: {}", o.text());
        assert_eq!(run(Job::program(n, [""; 0])).await.unwrap_err(), FsError::NotFound, "{n}");
    }
}

/// Following a link to another computer would sign in there.
#[tokio::test]
async fn looking_at_a_folder_contacts_nobody() {
    let d = tempfile::tempdir().unwrap();
    let m = LocalMachine::default();
    let far = r"\\relay-test.invalid\share";
    let started = Instant::now();
    if std::os::windows::fs::symlink_dir(far, d.path().join("away")).is_err() { eprintln!("SKIPPED: links cannot be created here"); return; }
    std::os::windows::fs::symlink_file(format!(r"{far}\a.png"), d.path().join("a.png")).unwrap();
    std::fs::write(d.path().join("b.txt"), "b").unwrap();
    let l = m.list(&at(d.path())).await.unwrap();
    assert_eq!(l.iter().filter(|e| e.kind == Kind::Other && e.symlink).count(), 2, "{l:?}");
    for p in ["a.png", "away/x.png"] { assert_eq!(m.read_below(&at(d.path()), &format!("{}/{p}", at(d.path())), 100).await.unwrap_err(), FsError::PermissionDenied); }
    // A repository that says it is kept there.
    std::fs::write(d.path().join(".git"), "gitdir: //relay-test.invalid/share/x.git\n").unwrap();
    assert!(git::status(&m, &at(d.path())).await.unwrap().is_none());
    assert!(git::index_version(&m, &format!("{}/b.txt", at(d.path()))).await.unwrap().is_none());
    assert!(started.elapsed() < Duration::from_secs(2), "somebody was looked for");
}

#[tokio::test]
async fn an_ordinary_repository_has_a_status() {
    let d = tempfile::tempdir().unwrap();
    let git = |a: &[&str]| std::process::Command::new("git").arg("-C").arg(d.path()).args(a).output().is_ok_and(|o| o.status.success());
    if !git(&["init", "-q"]) { eprintln!("SKIPPED: git is not installed"); return; }
    std::fs::write(d.path().join("a.txt"), "a").unwrap();
    let s = git::status(&LocalMachine::default(), &at(d.path())).await.unwrap().unwrap();
    assert_eq!(s.files.values().collect::<Vec<_>>(), [&git::FileStatus::Untracked], "{s:?}");
}

/// A saved file keeps what a new one in its place would not have.
#[tokio::test]
async fn saving_keeps_attributes_streams_and_access() {
    let d = tempfile::tempdir().unwrap();
    let (f, m) = (d.path().join("a.txt"), LocalMachine::default());
    std::fs::write(&f, "one").unwrap();
    std::fs::write(format!("{}:note", f.display()), "stream").unwrap();
    let run = |p: &str, a: &[&str]| { let o = std::process::Command::new(p).args(a).output().unwrap(); String::from_utf8_lossy(&o.stdout).into_owned() };
    let name = f.to_str().unwrap();
    run("icacls", &[name, "/deny", "*S-1-5-32-546:(R)"]); // guests
    run("attrib", &["+H", name]);
    let acl = run("icacls", &[name]);
    let l = sync::load(&m, &at(&f), 100).await.unwrap();
    let r = sync::save(&m, &at(&f), sync::Expect::Version(l.base.hash, 3), b"two", None).await.unwrap();
    assert!(matches!(r, sync::Saved::Ok(_)), "{r:?}");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
    assert_eq!(std::fs::read_to_string(format!("{}:note", f.display())).unwrap(), "stream");
    assert_eq!(run("icacls", &[name]), acl);
    assert!(run("attrib", &[name]).split(name).next().unwrap().contains('H'));
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "nothing is left beside it");

    // Open elsewhere without sharing: the file stays as it is.
    use std::os::windows::fs::OpenOptionsExt;
    let l = sync::load(&m, &at(&f), 100).await.unwrap();
    let held = std::fs::File::options().read(true).share_mode(1).open(&f).unwrap();
    assert!(sync::save(&m, &at(&f), sync::Expect::Version(l.base.hash, 3), b"six", None).await.is_err());
    drop(held);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "two");
    assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 1, "nothing is left beside it");
}

#[tokio::test]
async fn long_paths_and_letters_of_another_case() {
    let d = tempfile::tempdir().unwrap();
    let m = LocalMachine::default();
    let mut p = d.path().to_path_buf();
    for _ in 0..6 { p = p.join("x".repeat(50)); std::fs::create_dir(Path::new(&format!(r"\\?\{}", p.display()))).unwrap(); }
    let f = format!("{}/a.txt", at(&p));
    assert!(matches!(sync::save(&m, &f, sync::Expect::Absent, b"one", None).await.unwrap(), sync::Saved::Ok(_)));
    let l = sync::load(&m, &f, 100).await.unwrap();
    assert!(matches!(sync::save(&m, &f, sync::Expect::Version(l.base.hash, 3), b"two", None).await.unwrap(), sync::Saved::Ok(_)));
    m.rename(&f, &format!("{}/A.txt", at(&p))).await.unwrap();
    assert_eq!(m.list(&at(&p)).await.unwrap().iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["A.txt"]);
}

#[test]
fn the_shell_runs_in_a_terminal() {
    let d = tempfile::tempdir().unwrap();
    let mut t = Terminal::local(Some(&at(d.path())), "cmd.exe", Size { cols: 100, rows: 20 }, 100, Arc::new(|| {})).unwrap();
    t.write("set /a 6*7\r");
    let until = |t: &Terminal, what: &str, f: &dyn Fn(&Terminal) -> bool| { let s = Instant::now(); while !f(t) { assert!(s.elapsed() < Duration::from_secs(20), "{what}: {}", t.screen()); std::thread::sleep(Duration::from_millis(20)); } };
    until(&t, "result", &|t| t.screen().contains("42"));
    t.resize(Size { cols: 90, rows: 15 });
    t.write("exit\r");
    until(&t, "end", &|t| t.exited());
}

#[test]
fn the_keychain_opens_the_vault() {
    let d = tempfile::tempdir().unwrap();
    let mut v = Vault::at(d.path());
    v.create("master").unwrap();
    v.remember().unwrap();
    v.lock();
    v.unlock_from_keychain().unwrap();
    assert!(v.unlocked());
    v.forget().unwrap();
    v.lock();
    assert!(v.unlock_from_keychain().is_err());
}
