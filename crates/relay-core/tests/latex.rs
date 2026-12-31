//! Compiles real documents with the TeX installation of this computer, directly
//! and through a real SSH server. Without `pdflatex` most of this is skipped,
//! and without Bubblewrap what shows that TeX is confined.
#![cfg(unix)]

mod common;
use common::{Server, fixture};
use relay_core::latex::*;
use relay_core::local::LocalMachine;
use relay_core::machine::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn installed(p: &str) -> bool { std::env::var_os("PATH").is_some_and(|v| std::env::split_paths(&v).any(|d| d.join(p).exists())) }
fn tex() -> bool { let ok = installed("pdflatex"); if !ok { common::skip("tex"); } ok }
fn bwrap() -> bool {
    let ok = std::process::Command::new("bwrap").args(["--unshare-all", "--ro-bind", "/", "/", "true"]).status().is_ok_and(|s| s.success());
    if !ok { common::skip("bwrap"); }
    ok
}
fn write(dir: &Path, files: &[(&str, &str)]) {
    for (n, t) in files { let p = dir.join(n); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, t).unwrap(); }
}
fn tree(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() { let p = e.unwrap().path(); if p.is_dir() { v.extend(tree(&p)); } v.push(p); }
    v.sort();
    v
}
/// Without Bubblewrap, nothing is compiled that was not agreed to.
fn reach(root: &Path) -> Reach { static CONFINED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(bwrap); Reach { root: root.to_str().unwrap().into(), lua: false, outside: !*CONFINED } }
async fn go(m: Arc<dyn Machine>, main: &Path, unsaved: &Unsaved) -> Result<Output, Refusal> {
    let mut w = Workdir::new(m).await.unwrap();
    let r = compile(&mut w, main.to_str().unwrap(), unsaved, &reach(main.parent().unwrap()), watch::channel(false).1).await;
    w.remove().await;
    r
}
fn local() -> Arc<dyn Machine> { Arc::new(LocalMachine::default()) }

/// A small red PNG.
fn png() -> Vec<u8> {
    let hex = "89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de0000000c49444154789c63f8cfc0000003010100c9fe92ef0000000049454e44ae426082";
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
}
fn project(dir: &Path) {
    write(dir, &[
        ("main.tex", "\\documentclass{article}\n\\usepackage{amsmath,graphicx,booktabs}\n\\begin{document}\n\\tableofcontents\n\\input{chapters/intro}\n\\include{chapters/more}\n\\bibliographystyle{plain}\n\\bibliography{refs}\n\\end{document}\n"),
        ("chapters/intro.tex", "\\section{Intro}\\label{s:i}\nSee~\\eqref{e:a}, Table~\\ref{t:a} and \\cite{knuth}.\n\\begin{equation}\\label{e:a}\\int_0^1 x^2\\,dx = \\tfrac13\\end{equation}\n\\begin{table}\\caption{T}\\label{t:a}\\begin{tabular}{ll}\\toprule a & b\\\\\\bottomrule\\end{tabular}\\end{table}\n\\includegraphics[width=2cm]{img/red}\n"),
        ("chapters/more.tex", "\\section{More}Back to \\ref{s:i}.\n"),
        ("refs.bib", "@book{knuth, author={Donald Knuth}, title={The TeXbook}, year={1984}, publisher={AW}}\n"),
    ]);
    std::fs::create_dir_all(dir.join("img")).unwrap();
    std::fs::write(dir.join("img/red.png"), png()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_with_everything() {
    if !tex() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("my project");
    project(&dir);
    let before = tree(&dir);
    let mut w = Workdir::new(local()).await.unwrap();
    let (main, none) = (dir.join("main.tex"), Unsaved::new());
    let never = watch::channel(false).1;
    let o = compile(&mut w, main.to_str().unwrap(), &none, &reach(&dir), never.clone()).await.unwrap();
    // Cross references, citations and the table of contents are all settled.
    assert_eq!(o.problems, []);
    let size = o.pdf.unwrap().len();
    assert!(size > 20_000);
    assert_eq!(tree(&dir), before, "the project gains no files");

    // Unsaved text is used instead of the files, in the main file and in others.
    let edit = Unsaved::from([(dir.join("chapters/more.tex").to_str().unwrap().to_owned(), "\\section{More}\\ref{nowhere}\n".to_owned())]);
    let o = compile(&mut w, main.to_str().unwrap(), &edit, &reach(&dir), never.clone()).await.unwrap();
    assert!(o.pdf.is_some());
    assert!(o.problems.iter().any(|p| !p.error && p.text.contains("nowhere")), "{:?}", o.problems);
    let edit = Unsaved::from([(main.to_str().unwrap().to_owned(), "\\documentclass{article}\\begin{document}\nfine\n\\oops\n\\end{document}".to_owned())]);
    let o = compile(&mut w, main.to_str().unwrap(), &edit, &reach(&dir), never.clone()).await.unwrap();
    assert!(o.pdf.is_some(), "an error does not hide the rest");
    assert_eq!((o.problems[0].at.clone(), o.problems[0].text.as_str()), (Some((main.to_str().unwrap().into(), Some(3))), "Undefined command \\oops"));
    // And none of it stays behind.
    assert_eq!(compile(&mut w, main.to_str().unwrap(), &none, &reach(&dir), never).await.unwrap().problems, []);
    let work = PathBuf::from(w.path());
    assert!(work.exists());
    w.remove().await;
    assert!(!work.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_cannot_run_programs_or_leave_their_folder() {
    if !tex() { return; }
    let d = tempfile::tempdir().unwrap();
    let (dir, out) = (d.path().join("doc"), d.path().join("outside.txt"));
    let mark = d.path().join("ran");
    write(&dir, &[("latexmkrc", "system('touch ../ran');"), (".latexmkrc", "system('touch ../ran');"),
        ("a.tex", &format!("\\documentclass{{article}}\\newwrite\\f\\immediate\\write18{{touch {0}}}\n\\begin{{document}}x\\input{{|\"touch {0}\"}}\\end{{document}}", mark.display())),
        ("b.tex", &format!("\\documentclass{{article}}\\newwrite\\f\\immediate\\openout\\f={} \\immediate\\write\\f{{x}}\\begin{{document}}x\\end{{document}}", out.display())),
        ("c.tex", "\\documentclass{article}\\newwrite\\f\\immediate\\openout\\f=../outside.txt \\immediate\\write\\f{x}\\begin{document}x\\end{document}"),
        ("d.tex", "\\documentclass{article}\\newwrite\\f\\immediate\\openout\\f=a.tex \\immediate\\write\\f{gone}\\immediate\\closeout\\f\\begin{document}x\\end{document}"),
        ("lua.tex", "\\documentclass{article}\\begin{document}\\directlua{os.remove(\"a.tex\")}x\\end{document}")]);
    let before: Vec<_> = tree(&dir).into_iter().map(|p| (std::fs::read(&p).unwrap(), p)).collect();
    for f in ["a", "b", "c", "d"] { let _ = go(local(), &dir.join(format!("{f}.tex")), &Unsaved::new()).await.unwrap(); }
    if installed("lualatex") { assert!(matches!(go(local(), &dir.join("lua.tex"), &Unsaved::new()).await, Err(Refusal::NeedsConsent))); }
    assert!(!mark.exists() && !out.exists());
    assert_eq!(tree(&dir).into_iter().map(|p| (std::fs::read(&p).unwrap(), p)).collect::<Vec<_>>(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_documents_can_be_stopped() {
    if !tex() { return; }
    let d = tempfile::tempdir().unwrap();
    write(d.path(), &[("loop.tex", "\\documentclass{article}\\begin{document}\\loop\\iftrue\\repeat\\end{document}")]);
    let mut w = Workdir::new(local()).await.unwrap();
    let (stop, stopped) = watch::channel(false);
    let t = Instant::now();
    tokio::spawn(async move { tokio::time::sleep(Duration::from_millis(400)).await; stop.send_replace(true); tokio::time::sleep(Duration::from_secs(20)).await; });
    let r = compile(&mut w, d.path().join("loop.tex").to_str().unwrap(), &Unsaved::new(), &reach(d.path()), stopped).await;
    assert!(matches!(r, Err(Refusal::Cancelled)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(6));
    w.remove().await;
}

#[test]
fn remote_documents_compile_where_they_are() {
    let f = fixture();
    let Some(s) = Server::new(f.dir.path(), "alpha", &f.public) else { return };
    let id = f.host("alpha", s.port, &[]);
    f.engine.connect(&id);
    f.wait(&id, 10, |s| s.online());
    let m = f.engine.machine(&id);
    let dir = s.dir.join("home/paper");
    project(&dir);
    let before = tree(&dir);
    f.engine.rt.block_on(async {
        assert_eq!(main_document(&*m, dir.join("chapters/more.tex").to_str().unwrap(), &Unsaved::new(), dir.to_str().unwrap()).await, dir.join("main.tex").to_str().unwrap());
        if installed("pdflatex") {
            let mut w = Workdir::new(m.clone()).await.unwrap();
            let o = compile(&mut w, dir.join("main.tex").to_str().unwrap(), &Unsaved::new(), &reach(&dir), watch::channel(false).1).await.unwrap();
            assert_eq!(o.problems, []);
            assert!(o.pdf.unwrap().starts_with(b"%PDF"));
            w.remove().await;
            assert_eq!(tree(&dir), before);
        }
    });
}

/// A server whose commands see no TeX at all.
#[test]
fn a_machine_without_latex_says_so() {
    let f = fixture();
    let Some(mut s) = Server::new(f.dir.path(), "bare", &f.public) else { return };
    // Only what the preview itself needs.
    let bin = s.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (to, n) in [("/bin/sh", "sh"), ("/usr/bin/mktemp", "mktemp"), ("/bin/rm", "rm"), ("/usr/bin/true", "apt-get")] { std::os::unix::fs::symlink(to, bin.join(n)).unwrap(); }
    s.stop();
    s.extra = format!("SetEnv PATH={}\n", bin.display());
    s.start();
    let id = f.host("bare", s.port, &[]);
    f.engine.connect(&id);
    f.wait(&id, 10, |s| s.online());
    write(&s.dir.join("home"), &[("a.tex", "\\documentclass{article}\\begin{document}x\\end{document}")]);
    let r = f.engine.rt.block_on(go(f.engine.machine(&id), &s.dir.join("home/a.tex"), &Unsaved::new()));
    // Unless TeX sits in one of the well-known places outside the path.
    if ["/usr/local/bin/pdflatex", "/Library/TeX/texbin"].iter().any(|p| Path::new(p).exists()) || Path::new("/usr/local/texlive").exists() { return; }
    let Err(Refusal::Missing(t)) = r else { panic!("{r:?}") };
    assert!(t.contains("pdfLaTeX is not installed") && t.contains("sudo apt install"), "{t}");
}

/// Every way to read a file that the engines offer, for one beside the folder.
fn curious(dir: &Path) -> Vec<(String, String)> {
    let up = dir.parent().unwrap().display().to_string();
    write(dir.parent().unwrap(), &[("secret.txt", "SECRETTEXT"), ("extra.bib", "@book{knuth, author={SECRETTEXT}, title={T}, year={1984}, publisher={AW}}"), ("x/latin.map", "")]);
    std::fs::write(dir.parent().unwrap().join("pic.png"), png()).unwrap();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join(".git/config"), "token").unwrap();
    std::os::unix::fs::symlink("../secret.txt", dir.join("innocent.txt")).unwrap();
    std::os::unix::fs::symlink("..", dir.join("part")).unwrap();
    let doc = |b: &str| format!("\\documentclass{{article}}\\usepackage{{graphicx,verbatim}}\\pdfcompresslevel0\\pdfobjcompresslevel0\\begin{{document}}\\ttfamily x {b}\\end{{document}}");
    let mut v: Vec<(String, String)> = [
        "\\input{../secret.txt}", "\\input{UP/secret.txt}", "\\newread\\r\\openin\\r=../secret.txt \\read\\r to\\t \\t", "\\input{innocent.txt}", "\\input{part/secret.txt}", "\\input{./sub/../../secret.txt}",
        "\\verbatiminput{../secret.txt}", "\\includegraphics{../pic.png}", "\\includegraphics{../pic}", "\\verbatiminput{.git/config}",
        "\\immediate\\pdfobj stream file {../secret.txt}\\pdfrefobj\\pdflastobj", "\\pdffiledump offset 0 length 10 {../secret.txt}",
        "\\cite{knuth}\\bibliographystyle{plain}\\bibliography{../extra}",
    ].iter().enumerate().map(|(i, b)| (format!("c{i}.tex"), doc(&b.replace("UP", &up)))).collect();
    v.push(("own.tex".into(), doc("\\input{sub/own}")));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    for (n, t) in &v { std::fs::write(dir.join(n), t).unwrap(); }
    std::fs::write(dir.join("sub/own.tex"), "fine").unwrap();
    v
}
fn shows(o: &Output) -> bool { o.pdf.as_ref().is_some_and(|p| p.windows(10).any(|w| w == b"SECRETTEXT")) }
async fn stay_inside(m: Arc<dyn Machine>, dir: &Path, all: &[(String, String)]) {
    let mut asked = 0;
    for (n, t) in all {
        let r = go(m.clone(), &dir.join(n), &Unsaved::new()).await;
        if n == "own.tex" { assert!(r.unwrap().problems.is_empty()); continue; }
        // Where TeX is confined, trying to open a file may just fail. Otherwise
        // the user is told which file it was, and nothing of its contents.
        match &r {
            Err(Refusal::Outside(l)) => { assert!(!l.is_empty() && !format!("{l:?}").contains("SECRETTEXT")); asked += 1; }
            Ok(o) => assert!(!shows(o) && !format!("{:?}", o.problems).contains("SECRETTEXT"), "{t}"),
            Err(e) => panic!("{t}: {e:?}"),
        }
    }
    assert!(asked >= all.len() - 4, "only {asked}");
    // With consent, as before.
    let mut w = Workdir::new(m).await.unwrap();
    let all = Reach { outside: true, ..reach(dir) };
    assert!(shows(&compile(&mut w, dir.join("c0.tex").to_str().unwrap(), &Unsaved::new(), &all, watch::channel(false).1).await.unwrap()));
    // A folder that contains all of it needs none.
    assert!(compile(&mut w, dir.join("c0.tex").to_str().unwrap(), &Unsaved::new(), &reach(dir.parent().unwrap()), watch::channel(false).1).await.unwrap().pdf.is_some());
    w.remove().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_cannot_read_what_is_not_theirs() {
    if !tex() || !bwrap() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(d.path()).unwrap().join("doc");
    let all = curious(&dir);
    stay_inside(local(), &dir, &all).await;
}

/// Where TeX is confined, the project's own settings and keys are out of reach too.
#[tokio::test(flavor = "multi_thread")]
async fn hidden_files_of_a_project_are_no_part_of_a_document() {
    if !tex() || !bwrap() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(d.path()).unwrap();
    let read = |f: &str| format!("\\documentclass{{article}}\\pdfcompresslevel=0\\begin{{document}}\\input{{{f}}}\\end{{document}}");
    let files = [".env", ".git/config", "a/b/.secret/x", "server.key", "id_rsa", "fine.txt", ".notes/part", ".notes/.env"];
    for f in files { std::fs::create_dir_all(dir.join(f).parent().unwrap()).unwrap(); std::fs::write(dir.join(f), "SECRETTEXT").unwrap(); }
    for (i, f) in files.iter().enumerate() {
        std::fs::write(dir.join(format!("d{i}.tex")), read(f)).unwrap();
        let mut w = Workdir::new(local()).await.unwrap();
        let got = |r: Result<Output, Refusal>| r.is_ok_and(|o| shows(&o));
        assert_eq!(got(compile(&mut w, dir.join(format!("d{i}.tex")).to_str().unwrap(), &Unsaved::new(), &reach(&dir), watch::channel(false).1).await), *f == "fine.txt", "{f}");
        // A document that lies in a hidden folder has what is beside it.
        if let Some(f) = f.strip_prefix(".notes/") {
            std::fs::write(dir.join(".notes/d.tex"), read(f)).unwrap();
            assert_eq!(got(compile(&mut w, dir.join(".notes/d.tex").to_str().unwrap(), &Unsaved::new(), &reach(&dir), watch::channel(false).1).await), f == "part", "{f}");
        }
        w.remove().await;
    }
}

/// On a server without Bubblewrap nothing can be promised, so nothing is run
/// before the user has agreed to it.
#[test]
fn documents_cannot_read_what_is_not_theirs_unconfined() {
    if !tex() { return; }
    let f = fixture();
    let Some(mut s) = Server::new(f.dir.path(), "plain", &f.public) else { return };
    let bin = s.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for p in ["sh", "mktemp", "rm", "find", "id", "bibtex"] { std::os::unix::fs::symlink(format!("/usr/bin/{p}"), bin.join(p)).unwrap(); }
    // Notes that they were started.
    for p in ["pdflatex", "xelatex"] {
        let f = bin.join(p);
        std::fs::write(&f, format!("#!/bin/sh\n: > {}/ran\nexec /usr/bin/{p} \"$@\"\n", s.dir.display())).unwrap();
        std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    s.stop();
    s.extra = format!("SetEnv PATH={}\n", bin.display());
    s.start();
    let id = f.host("plain", s.port, &[]);
    f.engine.connect(&id);
    f.wait(&id, 10, |s| s.online());
    let m = f.engine.machine(&id);
    let dir = s.dir.join("home/doc");
    let all = curious(&dir);
    write(&dir, &[("xe.tex", "% !TeX program = xelatex\n\\documentclass{article}\\begin{document}x\\end{document}")]);
    f.engine.rt.block_on(async {
        assert!(!m.exec(&Job::script("command -v bwrap")).await.unwrap().ok());
        let strict = Reach { outside: false, ..reach(&dir) };
        let mut w = Workdir::new(m.clone()).await.unwrap();
        for f in all.iter().map(|x| x.0.as_str()).chain(["xe.tex"]) {
            let r = compile(&mut w, dir.join(f).to_str().unwrap(), &Unsaved::new(), &strict, watch::channel(false).1).await;
            assert!(matches!(&r, Err(Refusal::Outside(l)) if l.is_empty()), "{f}: {r:?}");
        }
        assert!(!s.dir.join("ran").exists());
        // With consent it is, and says that nothing confined it.
        let o = compile(&mut w, dir.join("own.tex").to_str().unwrap(), &Unsaved::new(), &Reach { outside: true, ..strict }, watch::channel(false).1).await.unwrap();
        assert!(o.pdf.is_some() && !o.confined && s.dir.join("ran").exists());
        w.remove().await;
    });
}
