//! Pages in a real browser. Skipped where no Chromium-family browser is installed.

use relay_preview::web::{Ask, Button, Event, Input, Page, find};
use relay_preview::{Fetch, Size};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

struct Web { page: Page, rx: mpsc::Receiver<Event>, asked: Arc<Mutex<Vec<String>>>, frame: Option<(u32, u32, Vec<u8>)>, scale: f32 }

/// Whether there is a browser. Where one is meant to be, there must be.
fn browser() -> bool {
    let ok = !find("").is_empty();
    assert!(ok || !std::env::var("RELAY_REQUIRE").unwrap_or_default().split(',').any(|w| w == "browser"), "no browser");
    if !ok { eprintln!("SKIPPED: no Chromium-family browser"); }
    ok
}

fn open(files: &[(&str, &str)], html: &str, scale: f32) -> Option<Web> {
    if !browser() { return None; }
    let files: HashMap<String, String> = files.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (a, (tx, rx)) = (asked.clone(), mpsc::channel());
    let fetch: Fetch = Arc::new(move |p, reply| { a.lock().unwrap().push(p.clone()); reply(files.get(&p).map(|f| f.clone().into_bytes())); });
    let page = Page::new(String::new(), fetch, move |e| { let _ = tx.send(e); });
    page.resize(Size { width: (400.0 * scale) as u32, height: (300.0 * scale) as u32, scale });
    page.load(html.into(), "/srv/site", "/srv/site/pages/index.html");
    Some(Web { page, rx, asked, frame: None, scale })
}

impl Web {
    /// Waits for an event, remembering the last picture.
    fn next<T>(&mut self, what: &str, f: impl Fn(&Event) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let e = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())).unwrap_or_else(|_| panic!("no {what}"));
            let hit = f(&e);
            match e { Event::Frame { width, height, rgba } => self.frame = Some((width, height, rgba)), Event::Failed(m) if hit.is_none() => panic!("{what}: {m}"), Event::Missing => panic!("{what}: no browser"), _ => {} }
            if let Some(t) = hit { return t; }
        }
    }
    /// Waits until the page shows a colour at a place in CSS pixels.
    fn colour(&mut self, x: f32, y: f32, c: [u8; 3]) {
        let s = self.scale;
        let at = move |w: u32, h: u32, d: &[u8]| { let (x, y) = ((x * s) as u32, (y * s) as u32); (x < w && y < h).then(|| { let i = ((y * w + x) * 4) as usize; [d[i], d[i + 1], d[i + 2]] }) };
        if self.frame.as_ref().is_some_and(|f| at(f.0, f.1, &f.2) == Some(c)) { return; }
        self.next(&format!("{c:?} at {x},{y}"), move |e| if let Event::Frame { width, height, rgba } = e { (at(*width, *height, rgba) == Some(c)).then_some(()) } else { None });
    }
    fn alert(&mut self) -> String { let t = self.next("message", |e| if let Event::Ask { text, .. } = e { Some(text.clone()) } else { None }); (self.page.answer())(Some(String::new())); t }
    fn click(&self, x: f32, y: f32) {
        self.page.input(Input::Move { x, y, mods: 0 });
        for down in [true, false] { self.page.input(Input::Button { x, y, button: Button::Left, down, mods: 0 }); }
    }
    fn typed(&self, c: char) {
        let u = c.to_ascii_uppercase();
        for down in [true, false] { self.page.input(Input::Key { down, repeat: false, key: c.into(), code: format!("Key{u}"), number: u as u32, text: Some(c.into()), mods: 0 }); }
    }
}

/// A browser takes no input for a page it has only just painted.
fn settle() { std::thread::sleep(Duration::from_millis(300)); }

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255, 255, 255];
const PAGE: &str = "<!DOCTYPE html><link rel=stylesheet href='../css/my%20style.css'><button class=b onclick=\"this.style.background='#0f0'\"></button>\
    <button class=b id=e></button><script src='../js/app.js'></script><script type=module>import {c} from '/js/mod.js'; m.style.background = c;</script><div class=b id=m></div>";

#[test]
fn scripts_run_and_answer_the_user() {
    let files = [("/srv/site/css/my style.css", "body{margin:0;background:#fff}.b{display:block;width:100px;height:50px;border:0;padding:0;background:#f00}"),
        ("/srv/site/js/app.js", "document.getElementById('e').addEventListener('click', () => { const d = document.createElement('div'); d.className = 'b'; d.style.background = '#00f'; document.body.append(d); });"),
        ("/srv/site/js/mod.js", "export const c = '#0000ff';")];
    // On ordinary and on dense displays.
    for scale in [1.0, 2.0] {
        let Some(mut w) = open(&files, PAGE, scale) else { return };
        w.colour(50.0, 125.0, BLUE);
        w.colour(50.0, 25.0, RED);
        assert_eq!(w.frame.as_ref().map(|f| (f.0, f.1)), Some(((400.0 * scale) as u32, (300.0 * scale) as u32)), "every pixel of the display is used");
        w.colour(50.0, 175.0, WHITE);
        settle();
        w.click(50.0, 25.0);
        w.colour(50.0, 25.0, GREEN);
        w.click(50.0, 75.0);
        w.colour(50.0, 175.0, BLUE);
        // An edit shows by itself.
        w.page.load(PAGE.replace("#0f0", "#00f"), "/srv/site", "/srv/site/pages/index.html");
        w.colour(50.0, 175.0, WHITE);
        w.colour(50.0, 125.0, BLUE);
        settle();
        w.click(50.0, 25.0);
        w.colour(50.0, 25.0, BLUE);
    }
}

#[test]
fn typing_lists_and_scrolling() {
    let html = |n: u32| format!("<!DOCTYPE html><style>body{{margin:0;height:3000px}}*{{box-sizing:border-box}}input,select{{display:block;width:200px;height:50px;margin:0}}</style>\
        <input id=i style='background:#0f0'><select id=s><option>one<option disabled>two<option value=3>three</select><div style='position:absolute;top:1000px;width:100px;height:400px;background:#f00'></div>\
        <script>i.onkeydown = e => {{ if (e.key === 'Enter') alert(i.value + {n}); }}; s.onchange = () => alert('chose ' + s.value);</script>");
    let Some(mut w) = open(&[], &html(1), 1.0) else { return };
    // White is what an empty page is, too.
    w.colour(150.0, 25.0, GREEN);
    settle();
    w.click(50.0, 25.0);
    for c in "hey".chars() { w.typed(c); }
    w.page.input(Input::Text(" déjà".into()));
    w.page.input(Input::Key { down: true, repeat: false, key: "Enter".into(), code: "Enter".into(), number: 13, text: Some("\r".into()), mods: 0 });
    assert_eq!(w.alert(), "hey déjà1");
    w.page.input(Input::SelectAll);
    w.page.copy(true);
    assert_eq!(w.next("the copy", |e| if let Event::Copied(s) = e { Some(s.clone()) } else { None }), "hey déjà");
    w.click(50.0, 75.0);
    let (rect, options, selected) = w.next("the list", |e| if let Event::Choose { rect, options, selected } = e { Some((*rect, options.clone(), *selected)) } else { None });
    assert_eq!((rect, selected), ([0.0, 50.0, 200.0, 50.0], 0));
    assert_eq!(options.iter().map(|o| (o.label.as_str(), o.enabled)).collect::<Vec<_>>(), [("one", true), ("two", false), ("three", true)]);
    w.page.choose(Some(2));
    assert_eq!(w.alert(), "chose 3");
    // The place on the page survives an edit.
    w.page.input(Input::Wheel { x: 300.0, y: 200.0, dx: 0.0, dy: 1000.0, mods: 0 });
    w.colour(50.0, 100.0, RED);
    w.page.load(html(2).replace("#f00", "#00f"), "/srv/site", "/srv/site/pages/index.html");
    w.colour(50.0, 100.0, BLUE);
}

#[test]
fn pages_cannot_reach_out() {
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    // A port that is free for one may be taken for the other.
    let (tcp, port, udp) = (0..100).find_map(|_| {
        let tcp = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        Some((tcp, port, std::net::UdpSocket::bind(("0.0.0.0", port)).ok()?))
    }).unwrap();
    let (h, h2) = (hits.clone(), hits.clone());
    std::thread::spawn(move || for c in tcp.incoming() { h.lock().unwrap().push(format!("tcp {:?}", c.map(|c| c.peer_addr()))); });
    std::thread::spawn(move || { let mut b = [0; 2000]; while let Ok(n) = udp.recv_from(&mut b) { h2.lock().unwrap().push(format!("udp {n:?}")); } });
    // Another address than the loopback one, as some rules treat that differently.
    let own = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| { s.connect("192.0.2.1:9")?; s.local_addr() }).map_or("127.0.0.1".to_owned(), |a| a.ip().to_string());
    let html = r#"<!DOCTYPE html><link rel=dns-prefetch href="//leak.example.com"><link rel=preconnect href="http://HOST"><link rel=prefetch href="http://HOST/a"><img src="http://HOST/b"><script src="http://user@HOST/c.js"></script>
<iframe src="http://HOST/d"></iframe><iframe src="file:///etc/passwd"></iframe><iframe id=inner></iframe>
<iframe sandbox="allow-scripts" srcdoc="<script>let r='none';try{new RTCPeerConnection();r='rtc'}catch{};fetch('http://HOST/e').then(()=>r='open',()=>{}).then(()=>setInterval(()=>parent.postMessage(r,'*'),50))</script>"></iframe><pre id=o></pre><script>
const o = [], t = async (k, f) => { let r; try { const v = await Promise.race([f(), new Promise((_, j) => setTimeout(j, 4000, Error('nothing')))]); r = 'OPEN ' + (v && v.status || v); } catch (e) { r = 'no'; } o.push(k + ' ' + r); };
const ev = (w, ok, bad) => new Promise((r, j) => { w[ok] = () => r('open'); w[bad] = () => j(); });
const sandboxed = new Promise(r => addEventListener('message', e => r(e.data)));
(async () => {
  await Promise.all([
    t('fetch', () => fetch('http://HOST/f', { mode: 'no-cors' })), t('loopback', () => fetch('http://127.0.0.1:PORT/f', { mode: 'no-cors' })), t('localhost', () => fetch('http://localhost:PORT/f', { mode: 'no-cors' })),
    t('file', () => fetch('file:///etc/passwd')), t('socket', () => ev(new WebSocket('ws://HOST/g'), 'onopen', 'onerror')), t('source', () => ev(new EventSource('http://HOST/h'), 'onopen', 'onerror')),
    t('transport', async () => { await new WebTransport('https://HOST/i').ready; return 'open'; }),
    t('rtc', async () => { const c = new RTCPeerConnection({ iceServers: [{ urls: 'stun:HOST' }] }); c.createDataChannel('x'); await c.setLocalDescription(await c.createOffer()); return 'made'; }),
    t('inner rtc', async () => { new (document.getElementById('inner').contentWindow.RTCPeerConnection)(); return 'made'; }),
    t('worker', () => new Promise((r, j) => { const w = new Worker(URL.createObjectURL(new Blob(["fetch('http://HOST/j',{mode:'no-cors'}).then(()=>postMessage(1),()=>postMessage(0))"]))); w.onmessage = e => e.data ? r('open') : j(); })),
    t('camera', () => navigator.mediaDevices.getUserMedia({ video: true })), t('location', () => new Promise((r, j) => navigator.geolocation.getCurrentPosition(r, j))), t('clipboard', () => navigator.clipboard.readText()),
    t('popup', async () => window.open('http://HOST/k') || Promise.reject()),
    t('hidden', async () => { const r = await fetch('/.env'); return r.ok ? r : Promise.reject(); }), t('nested hidden', async () => { const r = await fetch('/%2egit/config'); return r.ok ? r : Promise.reject(); }),
    t('above', async () => { const r = await fetch('/%2e%2e/%2e%2e/etc/passwd'); return r.ok ? r : Promise.reject(); }), t('backslash', async () => { const r = await fetch('/..%5c..%5csecret'); return r.ok ? r : Promise.reject(); }),
    t('own', async () => { const r = await fetch('/data.json'); return r.ok ? r : Promise.reject(); }),
  ]);
  navigator.sendBeacon('http://HOST/l', 'x');
  o.push('frame ' + await sandboxed);
  const f = document.createElement('form'); f.method = 'POST'; f.action = 'https://HOST/m'; document.body.append(f); f.submit();
  setTimeout(() => { location.href = 'https://HOST/n?' + o.length; }, 200);
  setTimeout(() => alert(o.join('\n')), 700);
})();</script>"#.replace("HOST", &format!("{own}:{port}")).replace("PORT", &port.to_string());
    let Some(mut w) = open(&[("/srv/site/data.json", "{}"), ("/srv/site/.env", "SECRET"), ("/srv/site/.git/config", "SECRET"), ("/etc/passwd", "SECRET")], &html, 1.0) else { return };
    let links = std::cell::Cell::new(0);
    let report = w.next("the report", |e| match e { Event::Link(_) => { links.set(links.get() + 1); None } Event::Ask { kind: Ask::Alert, text, .. } => Some(text.clone()), _ => None });
    let open: Vec<&str> = report.lines().filter(|l| !l.ends_with(" no")).collect();
    assert_eq!(open, ["own OPEN 200", "frame none"], "{report}");
    assert_eq!(links.get(), 0, "nothing leads out without the user");
    let asked = w.asked.lock().unwrap().clone();
    assert!(asked.iter().all(|p| p.starts_with("/srv/site/") && !p.contains("..") && !p.contains("/.")), "{asked:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(hits.lock().unwrap().is_empty(), "{:?}", hits.lock().unwrap());
}

#[test]
fn hidden_pages_can_give_their_memory_back() {
    let Some(mut w) = open(&[("/srv/site/pages/a.css", "body{margin:0;background:#00f}button{width:100px;height:50px;border:0;background:#f00}")], "<link rel=stylesheet href=a.css><button onclick=\"this.style.background='#0f0'\"></button>", 1.0) else { return };
    w.colour(50.0, 25.0, RED);
    // Not while someone looks at it.
    w.page.rest();
    w.click(50.0, 25.0);
    w.colour(50.0, 25.0, GREEN);
    w.page.show(false);
    w.page.rest();
    std::thread::sleep(Duration::from_millis(1500));
    // What is edited meanwhile starts nothing, but is there afterwards.
    w.page.load("<link rel=stylesheet href=a.css><button></button><p>".into(), "/srv/site", "/srv/site/pages/index.html");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(w.asked.lock().unwrap().iter().filter(|a| a.ends_with("a.css")).count(), 1);
    w.frame = None;
    w.page.show(true);
    w.colour(50.0, 25.0, RED);
    assert_eq!(w.asked.lock().unwrap().iter().filter(|a| a.ends_with("a.css")).count(), 2);
}

/// The display may change its size at any moment, as when a notice appears above
/// a page that has just asked for a file.
#[test]
fn the_last_picture_is_never_missing() {
    if !browser() { return; }
    let lost: Vec<u64> = std::thread::scope(|s| {
        let all: Vec<_> = (0..4).map(|n| s.spawn(move || (0..5).filter_map(|i| {
            let wait = (n * 5 + i) * 6;
            let mut w = open(&[], "<!DOCTYPE html><link rel=stylesheet href=missing.css><body style='margin:0'><div style='background:#f00;height:200px'></div>", 1.0)?;
            let end = Instant::now() + Duration::from_secs(20);
            while w.asked.lock().unwrap().is_empty() && Instant::now() < end { std::thread::sleep(Duration::from_millis(1)); }
            std::thread::sleep(Duration::from_millis(wait));
            w.page.resize(Size { width: 400, height: 276, scale: 1.0 });
            // Nothing else happens on the page, so what is shown now stays.
            let end = Instant::now() + Duration::from_secs(4);
            while let Ok(e) = w.rx.recv_timeout(end.saturating_duration_since(Instant::now())) { if let Event::Frame { width, height, rgba } = e { w.frame = Some((width, height, rgba)); if w.frame.as_ref().is_some_and(|f| f.1 == 276 && f.2[..3] == RED) { break; } } }
            let ok = w.frame.as_ref().is_some_and(|f| f.1 == 276 && f.2[..3] == RED);
            if !ok { eprintln!("after {wait} ms: {:?}", w.frame.as_ref().map(|f| (f.0, f.1, f.2[..3].to_vec()))); }
            (!ok).then_some(wait)
        }).collect::<Vec<_>>())).collect();
        all.into_iter().flat_map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(lost, [0; 0]);
}

#[test]
fn links_need_the_user() {
    let Some(mut w) = open(&[("/srv/site/pages/two.html", "<body style='margin:0;background:#0f0'>")],
        "<body style='margin:0;background:#00f'><a href='https://example.com/x' style='display:block;height:50px'>x</a><a href='two.html' style='display:block;height:50px'>x</a><a href='https://example.com/new' target=_blank style='display:block;height:50px'>x</a>", 1.0) else { return };
    w.colour(300.0, 200.0, BLUE);
    let link = |e: &Event| if let Event::Link(l) = e { Some(l.clone()) } else { None };
    w.click(4.0, 10.0);
    assert_eq!(w.next("the link", link), "https://example.com/x");
    w.click(4.0, 110.0);
    assert_eq!(w.next("the new window", link), "https://example.com/new");
    w.colour(300.0, 200.0, BLUE);
    w.click(4.0, 60.0);
    assert_eq!(w.next("the other page", |e| if let Event::Place(p) = e { Some(p.clone()) } else { None }).as_deref(), Some("pages/two.html"));
    w.colour(300.0, 200.0, GREEN);
    w.page.home();
    w.colour(300.0, 200.0, BLUE);
}

#[test]
fn stuck_and_nagging_pages_are_contained() {
    let Some(mut w) = open(&[], "<body style='background:#00f'><script>setInterval(() => alert('again'), 1)</script>", 1.0) else { return };
    for _ in 0..5 { assert_eq!(w.alert(), "again"); }
    w.colour(200.0, 100.0, BLUE);
    // An endless loop is ended by the next edit, without waiting for it to be noticed.
    w.page.load("<script>while (true) {}</script>".into(), "/srv/site", "/srv/site/pages/index.html");
    std::thread::sleep(Duration::from_secs(4));
    while w.rx.try_recv().is_ok() {}
    w.page.load("<body style='background:#0f0'>".into(), "/srv/site", "/srv/site/pages/index.html");
    w.colour(200.0, 100.0, GREEN);
    // A form for another server leads nowhere, and back.
    w.page.load("<body style='background:#00f'><form method=post action='http://192.0.2.1/x'></form><script>addEventListener('mousedown', () => { document.body.style.background = '#f00'; setTimeout(() => document.forms[0].submit(), 300); })</script>".into(), "/srv/site", "/srv/site/pages/index.html");
    w.colour(200.0, 100.0, BLUE);
    w.click(200.0, 100.0);
    w.colour(200.0, 100.0, RED);
    w.colour(200.0, 100.0, BLUE);
    // Left alone, it is ended after a while.
    w.page.load("<script>while (true) {}</script>".into(), "/srv/site", "/srv/site/pages/index.html");
    let m = w.next("the end", |e| if let Event::Failed(m) = e { Some(m.clone()) } else { None });
    assert!(m.contains("respond"), "{m}");
}

#[cfg(target_os = "linux")]
#[test]
fn the_browser_is_sandboxed_and_leaves_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let Some(mut w) = open(&[], "<body style='background:#00f'>", 1.0) else { return };
    w.colour(200.0, 100.0, BLUE);
    let read = |p: &str, f: &str| std::fs::read(format!("/proc/{p}/{f}")).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default();
    let parent = |p: &str| read(p, "stat").rsplit(") ").next().and_then(|s| s.split(' ').nth(1).map(String::from)).unwrap_or_default();
    let me = std::process::id().to_string();
    let ours = |p: &str| { let mut p = parent(p); while !p.is_empty() && p != "0" { if p == me { return true; } p = parent(&p); } false };
    let all: Vec<String> = std::fs::read_dir("/proc").unwrap().filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| n.parse::<u32>().is_ok() && ours(n) && read(n, "cmdline").contains("--user-data-dir=")).collect();
    let renderers: Vec<&String> = all.iter().filter(|p| read(p, "cmdline").contains("--type=renderer")).collect();
    assert!(!renderers.is_empty(), "{all:?}");
    // Cargo sets variables like CARGO_PKG_NAME for its tests; the browser must know none of them.
    assert!(std::env::vars().any(|v| v.0.starts_with("CARGO")));
    for p in &all { assert!(!read(p, "cmdline").contains("--no-sandbox")); assert!(!read(p, "environ").contains("CARGO"), "{}", read(p, "environ")); }
    for p in renderers { let s = read(p, "status"); assert!(s.contains("Seccomp:\t2") && s.contains("NoNewPrivs:\t1"), "{s}"); }
    let dirs: std::collections::BTreeSet<String> = all.iter().filter_map(|p| read(p, "cmdline").split(' ').find_map(|a| a.strip_prefix("--user-data-dir=").map(String::from))).collect();
    for d in dirs.iter().filter_map(|d| std::fs::metadata(d).ok()) { assert_eq!(d.permissions().mode() & 0o777, 0o700); }
    // Other tests run at the same time, so at least this page's folder must go.
    w.page.end();
    assert!(dirs.iter().any(|d| !std::path::Path::new(d).exists()), "{dirs:?}");
}

/// Not a test: a page whose program is killed by the one below.
#[cfg(unix)]
#[test]
#[ignore]
fn helper_shows_a_page() {
    let Some(mut w) = open(&[], "<body style='background:#00f'>", 1.0) else { return };
    w.colour(200.0, 100.0, BLUE);
    println!("shown");
    std::thread::sleep(Duration::from_secs(60));
}

#[cfg(target_os = "linux")]
#[test]
fn nothing_remains_when_the_program_is_killed() {
    use std::io::BufRead;
    if !browser() { return; }
    let tmp = tempfile::tempdir().unwrap();
    let mut c = std::process::Command::new(std::env::current_exe().unwrap()).args(["helper_shows_a_page", "--ignored", "--nocapture"]).env("TMPDIR", tmp.path()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let out = std::io::BufReader::new(c.stdout.take().unwrap());
    assert!(out.lines().any(|l| l.unwrap().contains("shown")));
    let profiles = || std::fs::read_dir(tmp.path()).unwrap().count();
    assert_eq!(profiles(), 1);
    c.kill().unwrap();
    c.wait().unwrap();
    let end = Instant::now() + Duration::from_secs(15);
    let running = || std::fs::read_dir("/proc").unwrap().filter_map(|e| std::fs::read(e.ok()?.path().join("cmdline")).ok()).any(|c| String::from_utf8_lossy(&c).contains(tmp.path().to_str().unwrap()));
    while profiles() > 0 || running() { assert!(Instant::now() < end, "left behind"); std::thread::sleep(Duration::from_millis(50)); }
}
