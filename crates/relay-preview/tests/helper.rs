//! The engines for Markdown and PDF in their own processes, which are this
//! program again: hence without the usual test harness.

use relay_preview::pdf::{self, Pages, PdfEvent};
use relay_preview::{Event, Place, Preview, Size, Style, serve};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn style() -> Style { Style { background: "#fff".into(), text: "#000".into(), muted: "#888".into(), accent: "#00f".into(), raised: "#eee".into(), border: "#ccc".into(), dark: false } }
fn frame(rx: &mpsc::Receiver<Event>, ok: impl Fn(&[u8]) -> bool) {
    let t = Instant::now();
    loop { match rx.recv_timeout(Duration::from_secs(30).saturating_sub(t.elapsed())).expect("no frame") { Event::Frame { width, rgba, .. } if width == 300 && ok(&rgba) => return, Event::Failed(e) => panic!("{e}"), _ => {} } }
}
#[cfg(unix)]
fn failed(rx: &mpsc::Receiver<Event>) -> String {
    let t = Instant::now();
    loop { if let Event::Failed(e) = rx.recv_timeout(Duration::from_secs(40).saturating_sub(t.elapsed())).expect("no failure") { return e; } }
}
fn engine() -> (Preview, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    let p = Preview::new(Place::Process(std::env::current_exe().unwrap(), vec!["--engine".into()]), Arc::new(|p, r| r((p == "/d/a.css").then(|| b"body{background:#f00}".to_vec()))), move |e| { let _ = tx.send(e); });
    p.resize(Size { width: 300, height: 200, scale: 1.0 });
    (p, rx)
}
fn red(b: &[u8]) -> bool { b[(199 * 300 + 5) * 4..][..4] == [255, 0, 0, 255] }

/// A document with these contents of pages of 100 by 100 points, and further objects.
fn document(pages: &[&[u8]], more: &[Vec<u8>]) -> Vec<u8> {
    let n = pages.len();
    let mut objects: Vec<Vec<u8>> = vec![b"<</Type/Catalog/Pages 2 0 R>>".to_vec(), format!("<</Type/Pages/Count {n}/Kids[{}]>>", (0..n).map(|i| format!("{} 0 R ", 3 + i)).collect::<String>()).into_bytes()];
    for i in 0..n { objects.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 100]/Contents {} 0 R/Resources<</XObject<</X {} 0 R>>>>>>", 3 + n + i, 3 + 2 * n).into_bytes()); }
    for p in pages { objects.push([format!("<</Length {}>>stream\n", p.len()).as_bytes(), p, b"\nendstream"].concat()); }
    objects.extend(more.iter().cloned());
    let (mut out, mut at) = (b"%PDF-1.4\n".to_vec(), Vec::new());
    for (i, o) in objects.iter().enumerate() { at.push(out.len()); out.extend(format!("{} 0 obj", i + 1).bytes()); out.extend(o); out.extend(b"endobj\n"); }
    let x = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n{}trailer<</Size {0}/Root 1 0 R>>\nstartxref\n{x}\n%%EOF", at.len() + 1, at.iter().map(|a| format!("{a:010} 00000 n \n")).collect::<String>()).bytes());
    out
}
const RED: &[u8] = b"1 0 0 rg 0 0 100 100 re f";
fn viewer(program: &str, args: &[&str]) -> (Pages, mpsc::Receiver<PdfEvent>) {
    let (tx, rx) = mpsc::channel();
    (Pages::new(Place::Process(program.into(), args.iter().map(|a| a.to_string()).collect()), move |e| { let _ = tx.send(e); }), rx)
}
fn answer(rx: &mpsc::Receiver<PdfEvent>, what: &str) -> PdfEvent { rx.recv_timeout(Duration::from_secs(50)).unwrap_or_else(|_| panic!("{what}: no answer")) }
/// Asks for a page and tells whether it is red, or blank.
fn drawn(p: &Pages, rx: &mpsc::Receiver<PdfEvent>, n: usize, what: &str) -> bool {
    p.want(vec![(n, 1.0)]);
    match answer(rx, what) { PdfEvent::Page { page, rgba, .. } if page == n => rgba[..4] == [255, 0, 0, 255], PdfEvent::Failed { error, .. } => panic!("{what}: {error}"), _ => panic!("{what}: something else") }
}

/// An engine that has 20 red pages, but ends when asked for the second or for one after the tenth.
fn fragile() {
    use std::io::{Read, Write};
    let (mut i, mut o) = (std::io::stdin(), std::io::stdout());
    let mut h = [0; 5];
    let mut version = vec![];
    while i.read_exact(&mut h).is_ok() {
        let mut b = vec![0; u32::from_le_bytes(h[..4].try_into().unwrap()) as usize];
        i.read_exact(&mut b).unwrap();
        let (tag, out) = if h[4] == b'l' { version = b[..8].to_vec(); (b'L', [&version[..], &[100f32.to_le_bytes(); 40].concat()].concat()) } else {
            if b[0] == 1 || b[0] >= 10 { std::process::abort(); }
            (b'P', [&version[..], &b, &(1u64 << 32 | 1).to_le_bytes(), &[255, 0, 0, 255]].concat())
        };
        o.write_all(&(out.len() as u32).to_le_bytes()).unwrap();
        o.write_all(&[tag]).unwrap();
        o.write_all(&out).unwrap();
        o.flush().unwrap();
    }
}

/// Documents that end their process, take for ever or answer nonsense.
fn pdf_documents() {
    let me = std::env::current_exe().unwrap();
    let me = me.to_str().unwrap();
    let good = Arc::new(document(&[RED, RED], &[]));
    std::thread::scope(|s| {
        let good = &good;
        s.spawn(move || {
            let (p, rx) = viewer(me, &["--pdf"]);
            p.load(1, good.clone(), "");
            assert!(matches!(answer(&rx, "good"), PdfEvent::Loaded { version: 1, pages } if pages == [(100.0, 100.0); 2]));
            assert!(drawn(&p, &rx, 0, "good") && drawn(&p, &rx, 1, "good"));
            p.text(vec![1]);
            assert!(matches!(answer(&rx, "its text"), PdfEvent::Text { page: 1, .. }));
            // One that cannot be read leaves it open.
            p.load(2, Arc::new(b"%PDF-1.7 half".to_vec()), "");
            assert!(matches!(answer(&rx, "half"), PdfEvent::Failed { version: 2, locked: false, .. }));
            assert!(drawn(&p, &rx, 1, "after half"));
        });
        // A page that ends the process stays blank, and only that one.
        s.spawn(move || {
            let (p, rx) = viewer(me, &["--fragile"]);
            p.load(3, good.clone(), "");
            assert!(matches!(answer(&rx, "fragile"), PdfEvent::Loaded { version: 3, pages } if pages.len() == 20));
            assert!(drawn(&p, &rx, 0, "before") && !drawn(&p, &rx, 1, "the bad one") && drawn(&p, &rx, 2, "after") && !drawn(&p, &rx, 1, "again"));
            // Until there are too many of them.
            for n in 10..17 { assert!(!drawn(&p, &rx, n, "more")); }
            p.want(vec![(17, 1.0)]);
            assert!(matches!(answer(&rx, "the last"), PdfEvent::Page { page: 17, width: 1, .. }));
            assert!(matches!(answer(&rx, "the end"), PdfEvent::Failed { version: 3, error, .. } if error.contains("too complex")));
        });
        // Real ways to exhaust it. Whether it manages is its own affair; this
        // process lives, and the next version is shown.
        let nest = |a: &str, b: &str, n: usize| [a.repeat(n), b.repeat(n)].concat().into_bytes();
        let bomb = { let mut v = [0x81, b'q', 0x81, b' '].repeat(1 << 20); v.push(0x80); v };
        let hard = [
            ("arrays", document(&[&nest("[", "]", 300_000)], &[])),
            ("dictionaries", document(&[&nest("/a<</b ", ">>", 200_000)], &[])),
            ("states", document(&[&nest("q ", "Q ", 3_000_000)], &[])),
            ("forms", document(&[b"/X Do /X Do"], &[b"<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Resources<</XObject<</X 5 0 R>>>>/Length 11>>stream\n/X Do /X Do\nendstream".to_vec()])),
            ("picture", document(&[b"100 0 0 100 0 0 cm /X Do"], &[b"<</Type/XObject/Subtype/Image/Width 200000/Height 200000/BitsPerComponent 8/ColorSpace/DeviceRGB/Length 1>>stream\nx\nendstream".to_vec()])),
            ("bomb", document(&[b"/X Do"], &[[format!("<</Type/XObject/Subtype/Form/BBox[0 0 100 100]/Filter/RunLengthDecode/Length {}>>stream\n", bomb.len()).as_bytes(), &bomb, b"\nendstream"].concat()])),
            ("objects", [b"%PDF-1.4\n1 0 obj".to_vec(), nest("[", "]", 1_000_000), b"endobj\ntrailer<</Root 1 0 R>>".to_vec()].concat()),
        ];
        for (name, d) in hard {
            s.spawn(move || {
                let t = Instant::now();
                let (p, rx) = viewer(me, &["--pdf"]);
                p.load(1, Arc::new(d), "");
                let how = match answer(&rx, name) { PdfEvent::Loaded { .. } => { let d = drawn(&p, &rx, 0, name); p.text(vec![0]); answer(&rx, name); if d { "drawn" } else { "blank" } } PdfEvent::Failed { .. } => "refused", _ => panic!("{name}") };
                p.load(2, good.clone(), "");
                assert!(matches!(answer(&rx, name), PdfEvent::Loaded { version: 2, .. }) && drawn(&p, &rx, 0, name));
                println!("pdf {name}: {how}, {:.1} s", t.elapsed().as_secs_f32());
            });
        }
        // One that answers nonsense, and one that does not answer.
        #[cfg(unix)]
        for (script, version, says) in [("head -c 3000 /dev/zero; sleep 60", 1, "too complex"), ("sleep 60", 2, "too long")] {
            s.spawn(move || {
                let (p, rx) = viewer("/bin/sh", &["-c", script]);
                p.load(version, good.clone(), "");
                assert!(matches!(answer(&rx, script), PdfEvent::Failed { error, .. } if error.contains(says)));
            });
        }
    });
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--pdf") {
        return pdf::serve();
    }
    if std::env::args().nth(1).as_deref() == Some("--fragile") { return fragile(); }
    if std::env::args().nth(1).as_deref() == Some("--engine") { return serve(); }

    // Pages, their files and links work as before.
    let (p, rx) = engine();
    p.load_html("<link rel=stylesheet href=a.css><a href='x.md' style='display:block;height:40px'>x</a>".into(), "/d/i.html");
    frame(&rx, red);
    p.click(20.0, 20.0);
    loop { if let Event::Link(l) = rx.recv_timeout(Duration::from_secs(20)).expect("no link") { assert_eq!(l, "x.md"); break; } }

    // Documents that nest without measure end only their own preview, and the
    // next version is shown again.
    let deep: [(&str, String); 5] = [
        ("quotes", format!("{} x", ">".repeat(60_000))),
        ("lists", (0..3000).map(|i| format!("{}- x\n", " ".repeat(i * 2))).collect()),
        ("elements", format!("{}x", "<div>".repeat(200_000))),
        ("inline", format!("{}x", "<b><i>".repeat(100_000))),
        ("svg", format!("<svg>{}</svg>", "<g>".repeat(100_000))),
    ];
    std::thread::scope(|s| { s.spawn(pdf_documents); for (name, text) in deep {
        s.spawn(move || {
            let (p, rx) = engine();
            p.load_markdown(text, "/d/i.md", &style());
            let t = Instant::now();
            // Whether the engine manages is its own affair; this process lives.
            loop {
                match rx.recv_timeout(Duration::from_secs(40).saturating_sub(t.elapsed())).unwrap_or_else(|_| panic!("{name}: no answer")) { Event::Frame { .. } | Event::Failed(_) => break, _ => {} }
            }
            while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
            p.load_html("<link rel=stylesheet href=a.css>".into(), "/d/i.html");
            let t = Instant::now();
            loop { match rx.recv_timeout(Duration::from_secs(40).saturating_sub(t.elapsed())).unwrap_or_else(|_| panic!("{name}: not shown again")) { Event::Frame { rgba, .. } if red(&rgba) => break, _ => {} } }
        });
    } });
    #[cfg(target_os = "linux")]
    {
        // Nothing keeps running.
        let all = || std::fs::read_dir("/proc/self/task").unwrap().flatten().filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok()).collect::<String>().split_whitespace().count();
        let t = Instant::now();
        while all() > 1 { assert!(t.elapsed() < Duration::from_secs(10), "engines were left behind"); std::thread::sleep(Duration::from_millis(20)); }
        drop(p);
        while all() > 0 { assert!(t.elapsed() < Duration::from_secs(10), "the engine was left behind"); std::thread::sleep(Duration::from_millis(20)); }
    }

    // A program that says nothing is given up.
    #[cfg(unix)]
    {
        let (tx, rx) = mpsc::channel();
        let p = Preview::new(Place::Process("/bin/sleep".into(), vec!["60".into()]), Arc::new(|_, r| r(None)), move |e| { let _ = tx.send(e); });
        p.load_html("x".into(), "/d/i.html");
        assert!(failed(&rx).contains("too long"));
    }
    println!("helper: ok");
}
