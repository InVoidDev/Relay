//! Renders Markdown and HTML to images, in a process of its own.
//!
//! Pages with scripts are shown by an installed browser, see `web`. The engine
//! here runs no scripts and has no network or file access: every resource
//! goes through the `Fetch` callback, which only ever sees plain paths.

mod helper;
pub mod pdf;
pub mod picture;
pub mod web;

use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, DataUriNetProvider, NetHandler, NetProvider, Request};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};

pub use helper::serve;
pub type Reply = Box<dyn FnOnce(Option<Vec<u8>>) + Send>;
/// Loads the file at an absolute path of the document's machine.
pub type Fetch = Arc<dyn Fn(String, Reply) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Size { pub width: u32, pub height: u32, pub scale: f32 }

/// Colours for Markdown, as CSS values.
#[derive(Clone, PartialEq)]
pub struct Style { pub background: String, pub text: String, pub muted: String, pub accent: String, pub raised: String, pub border: String, pub dark: bool }

enum Msg { Load { text: String, path: String, style: Option<Style> }, Size(Size), Scroll(f32, f32), Click(f32, f32), Wake, /** Answered when everything before it is done. */ Ping(u64) }

#[derive(Debug)]
pub enum Event {
    /// The visible part in physical pixels; positions and `content` are in CSS pixels.
    Frame { width: u32, height: u32, rgba: Vec<u8>, scroll: (f32, f32), content: (f32, f32) },
    /// A link was clicked; `#fragment` links are followed internally.
    Link(String),
    Failed(String),
}

/// Where the engine runs.
pub enum Place {
    /// In this process. An extreme document can end all of it: for tests only.
    Thread,
    /// In a process of its own, which is this program started with these
    /// arguments. It must call `serve` then.
    Process(std::path::PathBuf, Vec<String>),
}

/// A live preview. Dropping it ends its thread or process.
pub struct Preview { tx: mpsc::Sender<Msg> }

impl Preview {
    pub fn new(place: Place, fetch: Fetch, emit: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let wake = tx.clone();
        match place {
            Place::Thread => std::thread::Builder::new().name("preview".into()).stack_size(16 << 20).spawn(move || run(rx, wake, fetch, emit, |_| {})),
            Place::Process(program, args) => std::thread::Builder::new().name("preview".into()).spawn(move || helper::Host::new(program, args, fetch, Arc::new(emit)).run(rx)),
        }.expect("cannot start a thread");
        Self { tx }
    }
    pub fn load_html(&self, text: String, path: &str) { let _ = self.tx.send(Msg::Load { text, path: path.into(), style: None }); }
    pub fn load_markdown(&self, text: String, path: &str, style: &Style) { let _ = self.tx.send(Msg::Load { text, path: path.into(), style: Some(style.clone()) }); }
    pub fn resize(&self, s: Size) { let _ = self.tx.send(Msg::Size(s)); }
    pub fn scroll_to(&self, x: f32, y: f32) { let _ = self.tx.send(Msg::Scroll(x, y)); }
    pub fn click(&self, x: f32, y: f32) { let _ = self.tx.send(Msg::Click(x, y)); }
}

pub fn markdown(text: &str, s: &Style) -> String {
    use pulldown_cmark::{Options, Parser, html};
    // Front matter is data, not text.
    let o = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM | Options::ENABLE_HEADING_ATTRIBUTES | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut body = String::new();
    html::push_html(&mut body, Parser::new_ext(text, o));
    let Style { background, text, muted, accent, raised, border, .. } = s;
    format!("<!DOCTYPE html><html><head><style>\
        html{{background:{background};color:{text};font:15px/1.6 sans-serif}}body{{max-width:820px;margin:0 auto;padding:22px 28px 60px}}\
        a{{color:{accent}}}h1,h2{{border-bottom:1px solid {border};padding-bottom:.25em}}h1,h2,h3,h4,h5,h6{{line-height:1.25;margin:1.4em 0 .6em}}\
        code,pre{{font-family:monospace;font-size:13px;background:{raised};border-radius:4px}}code{{padding:2px 4px}}pre{{padding:12px;overflow:auto}}pre code{{padding:0}}\
        blockquote{{margin:1em 0;padding:0 1em;color:{muted};border-left:3px solid {border}}}img{{max-width:100%}}\
        table{{border-collapse:collapse}}td,th{{border:1px solid {border};padding:5px 11px}}hr{{border:0;border-top:1px solid {border};margin:1.6em 0}}\
        </style></head><body>{body}</body></html>")
}

struct Net { fetch: Fetch, wake: mpsc::Sender<Msg>, data: DataUriNetProvider }

impl NetProvider for Net {
    fn fetch(&self, id: usize, r: Request, handler: Box<dyn NetHandler>) {
        let url = r.url.to_string();
        match r.url.scheme() {
            "data" => { self.data.fetch(id, r, handler); let _ = self.wake.send(Msg::Wake); }
            "relay" if r.url.host_str() == Some("doc") => {
                let wake = self.wake.clone();
                (self.fetch)(percent_decode(r.url.path()), Box::new(move |b| {
                    match b { Some(b) => handler.bytes(url, Bytes::from(b)), None => handler.error(url, "not available".into()) }
                    let _ = wake.send(Msg::Wake);
                }));
            }
            // No network: opening a file must not tell anyone about it.
            _ => { handler.error(url, "blocked".into()); let _ = self.wake.send(Msg::Wake); }
        }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        if let Some(h) = hex { out.push(h); i += 3; } else { out.push(b[i]); i += 1; }
    }
    String::from_utf8_lossy(&out).into_owned()
}
fn percent_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn run(rx: mpsc::Receiver<Msg>, wake: mpsc::Sender<Msg>, fetch: Fetch, emit: impl Fn(Event), done: impl Fn(u64)) {
    let net: Arc<dyn NetProvider> = Arc::new(Net { fetch, wake: wake.clone(), data: DataUriNetProvider::default() });
    let mut doc: Option<HtmlDocument> = None;
    let mut size = Size { width: 0, height: 0, scale: 1.0 };
    let mut renderer: Option<VelloCpuImageRenderer> = None;
    let mut scroll = (0f32, 0f32);
    while let Ok(first) = rx.recv() {
        // Only the newest of queued loads, sizes and positions matters.
        let (mut load, mut clicks, mut pings) = (None, Vec::new(), Vec::new());
        for m in std::iter::once(first).chain(rx.try_iter()) {
            match m {
                Msg::Load { text, path, style } => load = Some((text, path, style)),
                Msg::Size(s) => { if s != size { renderer = None; } size = s; }
                Msg::Scroll(x, y) => scroll = (x, y),
                Msg::Click(x, y) => clicks.push((x, y)),
                Msg::Wake => {}
                Msg::Ping(n) => pings.push(n),
            }
        }
        // The engine is young; a failure must stay inside this preview.
        let r = catch_unwind(AssertUnwindSafe(|| {
            let viewport = || Viewport::new(size.width.clamp(1, 8192), size.height.clamp(1, 8192), size.scale, ColorScheme::Light);
            if let Some((text, path, style)) = load {
                let html = match &style { Some(s) => markdown(&text, s), None => text };
                doc = Some(HtmlDocument::from_html(&html, DocumentConfig {
                    viewport: Some(viewport()), base_url: Some(format!("relay://doc/{}", percent_encode(path.trim_start_matches('/')))), net_provider: Some(net.clone()), ..Default::default()
                }));
            }
            let Some(d) = &mut doc else { return };
            if size.width == 0 || size.height == 0 { return; }
            if d.viewport().window_size != viewport().window_size || d.viewport().hidpi_scale != size.scale { d.set_viewport(viewport()); }
            d.resolve_at_time_origin();
            if d.has_pending_critical_resources() { return; }
            for (x, y) in clicks {
                let link = d.hit(x, y).and_then(|h| d.node_chain(h.node_id).into_iter().find_map(|n| {
                    let e = d.get_node(n)?.element_data()?;
                    (&*e.name.local == "a").then(|| e.attrs().iter().find(|a| &*a.name.local == "href").map(|a| a.value.to_string()))?
                }));
                match link {
                    Some(l) if l.starts_with('#') => { d.scroll_to_fragment(&l[1..]); d.resolve_at_time_origin(); scroll = position(d); }
                    Some(l) => emit(Event::Link(l)),
                    None => {}
                }
            }
            let at = d.viewport_scroll();
            d.scroll_viewport_by(at.x - scroll.0 as f64, at.y - scroll.1 as f64);
            scroll = position(d);
            let l = d.root_element().final_layout();
            let content = (l.size.width.max(l.scrollable_overflow_rect.right()), l.size.height.max(l.scrollable_overflow_rect.bottom()));
            let (w, h) = d.viewport().window_size;
            let r = renderer.get_or_insert_with(|| VelloCpuImageRenderer::new(w, h));
            r.reset();
            let mut rgba = Vec::new();
            // The document knows its scale; another factor here would enlarge it twice.
            r.render_to_vec(|s| blitz_paint::paint_scene(s, d, 1.0, w, h, 0, 0), &mut rgba);
            emit(Event::Frame { width: w, height: h, rgba, scroll, content });
        }));
        if r.is_err() { (doc, renderer) = (None, None); emit(Event::Failed("This document could not be displayed.".into())); }
        for n in pings { done(n); }
    }
}

fn position(d: &HtmlDocument) -> (f32, f32) { let p = d.viewport_scroll(); (p.x as f32, p.y as f32) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    #[test]
    fn renders_isolated_with_relative_resources() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let (tx, rx) = mpsc::channel();
        let p = Preview::new(Place::Thread, Arc::new(move |path, reply| {
            a.lock().unwrap().push(path.clone());
            reply((path == "/srv/my site/css/a b.css").then(|| b"body{background:#ff0000;margin:0;height:3000px}".to_vec()));
        }), move |e| { let _ = tx.send(e); });
        p.resize(Size { width: 200, height: 100, scale: 1.0 });
        p.load_html("<html><head><link rel=stylesheet href='../css/a%20b.css'></head><body><a href='other.html' style='display:block;height:50px'>x</a><img src='http://example.com/t.png'><script>document.title='x'</script></body></html>".into(), "/srv/my site/pages/index.html");
        let height;
        let frame = loop {
            match rx.recv_timeout(Duration::from_secs(20)).expect("no frame") {
                Event::Frame { rgba, content, .. } if content.1 > 2000.0 => { height = content.1; break rgba; }
                Event::Frame { .. } => {}
                e => panic!("{e:?}"),
            }
        };
        assert!(height >= 3000.0);
        assert_eq!(frame.len(), 200 * 100 * 4);
        assert_eq!(&frame[(90 * 200 + 150) * 4..][..4], &[255, 0, 0, 255], "relative stylesheet applies");
        p.click(5.0, 5.0);
        let mut link = None;
        while let Ok(e) = rx.recv_timeout(Duration::from_secs(2)) { if let Event::Link(l) = e { link = Some(l); break; } }
        assert_eq!(link.as_deref(), Some("other.html"));
        p.scroll_to(0.0, 1500.0);
        let y = loop { if let Event::Frame { scroll, .. } = rx.recv_timeout(Duration::from_secs(5)).unwrap() && scroll.1 > 0.0 { break scroll.1; } };
        assert_eq!(y, 1500.0);
        assert_eq!(*asked.lock().unwrap(), ["/srv/my site/css/a b.css"], "nothing else is requested");
    }

    #[test]
    fn pages_fill_the_panel_at_every_scale() {
        const PAGE: &str = "<style>body{margin:0;background:#fff}.c{width:100px;height:50px;margin:0 auto;background:#f00}.r{position:absolute;right:0;top:60px;width:20px;height:20px;background:#00f}\
            .w{width:50vw;height:20px;margin-top:60px;background:#0f0}@media(max-width:300px){.c{background:#ff0}}</style><div class=c></div><div class=r></div><div class=w></div>";
        let (tx, rx) = mpsc::channel();
        let p = Preview::new(Place::Thread, Arc::new(|_, r| r(None)), move |e| { let _ = tx.send(e); });
        p.load_html(PAGE.into(), "/a.html");
        // The same panel on displays of different density, then narrower and wider ones.
        for (w, scale) in [(400u32, 1.0f32), (400, 2.0), (400, 1.25), (250, 2.0), (900, 1.5)] {
            let px = |v: f32| (v * scale).round() as usize;
            let s = Size { width: px(w as f32) as u32, height: px(200.0) as u32, scale };
            p.resize(s);
            let (rgba, content) = loop { if let Event::Frame { width, height, rgba, content, .. } = rx.recv_timeout(Duration::from_secs(20)).expect("no frame") && (width, height) == (s.width, s.height) { break (rgba, content); } };
            let at = |x: f32, y: f32| rgba[(px(y) * s.width as usize + px(x)) * 4..][..3].to_vec();
            let (w, middle) = (w as f32, w as f32 / 2.0);
            let box_color = if w <= 300.0 { [255, 255, 0] } else { [255, 0, 0] };
            assert_eq!([at(middle, 25.0), at(middle - 45.0, 25.0), at(middle + 45.0, 25.0)], [box_color; 3], "centred at {w} x {scale}");
            assert_eq!([at(middle - 55.0, 25.0), at(middle + 55.0, 25.0), at(middle, 55.0)], [[255; 3]; 3], "of the right size at {w} x {scale}");
            assert_eq!(at(w - 10.0, 70.0), [0, 0, 255], "the right edge is visible");
            assert_eq!((at(middle - 4.0, 120.0), at(middle + 4.0, 120.0)), (vec![0, 255, 0], vec![255; 3]), "vw follows the panel");
            assert!(content.0 <= w + 1.0, "nothing to scroll sideways: {content:?} in {w}");
        }
        // A page that needs more room can be scrolled to its right edge.
        p.load_html("<body style='margin:0'><div style='width:1000px;height:40px;background:linear-gradient(90deg,#fff 900px,#f00 900px)'></div>".into(), "/a.html");
        p.scroll_to(5000.0, 0.0);
        let x = loop { if let Event::Frame { scroll, content, .. } = rx.recv_timeout(Duration::from_secs(20)).unwrap() && scroll.0 > 0.0 { assert_eq!(content.0, 1000.0); break scroll.0; } };
        assert_eq!(x, 100.0);
    }

    #[test]
    fn markdown_features() {
        let s = Style { background: "#fff".into(), text: "#000".into(), muted: "#888".into(), accent: "#00f".into(), raised: "#eee".into(), border: "#ccc".into(), dark: false };
        let h = markdown("---\ntitle: x\n---\n# Hi\n\n|a|b|\n|-|-|\n|1|2|\n\n- [x] done\n", &s);
        assert!(h.contains("<h1>Hi</h1>") && h.contains("<table>") && h.contains("checkbox") && !h.contains("title: x"));
    }
}
