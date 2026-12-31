//! The Markdown engine in its own process, which is this program again: hence
//! without the usual test harness.

use relay_preview::{Event, Place, Preview, Size, Style, serve};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn style() -> Style { Style { background: "#fff".into(), text: "#000".into(), muted: "#888".into(), accent: "#00f".into(), raised: "#eee".into(), border: "#ccc".into(), dark: false } }
fn frame(rx: &mpsc::Receiver<Event>, ok: impl Fn(&[u8]) -> bool) {
    let t = Instant::now();
    loop { match rx.recv_timeout(Duration::from_secs(30).saturating_sub(t.elapsed())).expect("no frame") { Event::Frame { width, rgba, .. } if width == 300 && ok(&rgba) => return, Event::Failed(e) => panic!("{e}"), _ => {} } }
}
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

fn main() {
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
    std::thread::scope(|s| for (name, text) in deep {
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
    });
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
