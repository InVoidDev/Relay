//! Compiles real documents with the TeX installation of this computer, directly
//! and through a real SSH server. Without `pdflatex` most of this is skipped.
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
fn write(dir: &Path, files: &[(&str, &str)]) {
    for (n, t) in files { let p = dir.join(n); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, t).unwrap(); }
}
fn tree(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for e in std::fs::read_dir(dir).unwrap() { let p = e.unwrap().path(); if p.is_dir() { v.extend(tree(&p)); } v.push(p); }
    v.sort();
    v
}
async fn go(m: Arc<dyn Machine>, main: &Path, unsaved: &Unsaved) -> Result<Output, Refusal> {
    let mut w = Workdir::new(m).await.unwrap();
    let r = compile(&mut w, main.to_str().unwrap(), unsaved, false, watch::channel(false).1).await;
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
    if !installed("pdflatex") { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("my project");
    project(&dir);
    let before = tree(&dir);
    let mut w = Workdir::new(local()).await.unwrap();
    let (main, none) = (dir.join("main.tex"), Unsaved::new());
    let never = watch::channel(false).1;
    let o = compile(&mut w, main.to_str().unwrap(), &none, false, never.clone()).await.unwrap();
    // Cross references, citations and the table of contents are all settled.
    assert_eq!(o.problems, []);
    let size = o.pdf.unwrap().len();
    assert!(size > 20_000);
    assert_eq!(tree(&dir), before, "the project gains no files");

    // Unsaved text is used instead of the files, in the main file and in others.
    let edit = Unsaved::from([(dir.join("chapters/more.tex").to_str().unwrap().to_owned(), "\\section{More}\\ref{nowhere}\n".to_owned())]);
    let o = compile(&mut w, main.to_str().unwrap(), &edit, false, never.clone()).await.unwrap();
    assert!(o.pdf.is_some());
    assert!(o.problems.iter().any(|p| !p.error && p.text.contains("nowhere")), "{:?}", o.problems);
    let edit = Unsaved::from([(main.to_str().unwrap().to_owned(), "\\documentclass{article}\\begin{document}\nfine\n\\oops\n\\end{document}".to_owned())]);
    let o = compile(&mut w, main.to_str().unwrap(), &edit, false, never.clone()).await.unwrap();
    assert!(o.pdf.is_some(), "an error does not hide the rest");
    assert_eq!((o.problems[0].at.clone(), o.problems[0].text.as_str()), (Some((main.to_str().unwrap().into(), Some(3))), "Undefined command \\oops"));
    // And none of it stays behind.
    assert_eq!(compile(&mut w, main.to_str().unwrap(), &none, false, never).await.unwrap().problems, []);
    let work = PathBuf::from(w.path());
    assert!(work.exists());
    w.remove().await;
    assert!(!work.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_cannot_run_programs_or_leave_their_folder() {
    if !installed("pdflatex") { return; }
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
    if !installed("pdflatex") { return; }
    let d = tempfile::tempdir().unwrap();
    write(d.path(), &[("loop.tex", "\\documentclass{article}\\begin{document}\\loop\\iftrue\\repeat\\end{document}")]);
    let mut w = Workdir::new(local()).await.unwrap();
    let (stop, stopped) = watch::channel(false);
    let t = Instant::now();
    tokio::spawn(async move { tokio::time::sleep(Duration::from_millis(400)).await; stop.send_replace(true); tokio::time::sleep(Duration::from_secs(20)).await; });
    let r = compile(&mut w, d.path().join("loop.tex").to_str().unwrap(), &Unsaved::new(), false, stopped).await;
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
            let o = compile(&mut w, dir.join("main.tex").to_str().unwrap(), &Unsaved::new(), false, watch::channel(false).1).await.unwrap();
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
    for p in ["sh", "mktemp", "rm", "apt-get"] { std::os::unix::fs::symlink(if p == "apt-get" { "/bin/true".into() } else { format!("/usr/bin/{p}") }, bin.join(p)).unwrap(); }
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
