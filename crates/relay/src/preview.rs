//! Live Markdown and HTML previews beside their source.
//!
//! HTML runs in an installed browser (`web_view.rs`); without one, and for
//! Markdown, a small engine without scripts draws the page.

use crate::app::{App, DocId};
use egui::{Color32, Rect, RichText, Sense, Ui, Vec2};
use relay_core::document::Document;
use relay_core::{Location, machine::Machine, path};
use relay_preview::{Event, Fetch, Preview, Size, Style};
use std::collections::HashMap;
use std::sync::Arc;

struct Live {
    engine: Preview,
    doc: DocId,
    loaded: Option<(u64, Style)>,
    size: Option<Size>,
    frame: Option<egui::TextureHandle>,
    scroll: Vec2,
    /// The position asked for; may be ahead of the frame shown.
    target: Vec2,
    content: Vec2,
    error: Option<String>,
}

/// Running previews by tab.
#[derive(Default)]
pub struct Previews { live: HashMap<u64, Live>, pub web: HashMap<u64, crate::web_view::Web>, /** The setting with which no browser was found. */ pub missing: Option<String>, pub svg: HashMap<u64, crate::picture::SvgLive> }

const MAX_RESOURCE: u64 = 32 << 20;

pub fn supported(d: &Document) -> bool { is_markdown(d) || is_html(d) || is_svg(d) || crate::latex::is_latex(d) }
fn ext(d: &Document) -> String { d.location.as_ref().map(|l| path::extension(&l.path).to_lowercase()).unwrap_or_default() }
fn is_markdown(d: &Document) -> bool { matches!(ext(d).as_str(), "md" | "markdown" | "mdown" | "mkd") || d.syntax.contains("Markdown") }
fn is_svg(d: &Document) -> bool { ext(d) == "svg" }
fn is_html(d: &Document) -> bool { matches!(ext(d).as_str(), "html" | "htm" | "xhtml") || d.syntax == "HTML" }

impl Previews {
    #[cfg(test)]
    pub fn height(&self, tab: u64) -> Option<f32> { self.live.get(&tab).filter(|l| l.frame.is_some()).map(|l| l.content.y) }
    /// Resources may have changed: load everything again.
    pub fn invalidate(&mut self) { for l in self.live.values_mut() { l.loaded = None; } for w in self.web.values_mut() { w.loaded = None; } }
    /// Ends all browsers and waits until their files are gone.
    pub fn end(&mut self) { for (_, w) in self.web.drain() { w.page.end(); } }
    /// Ends previews whose tab no longer shows one.
    #[cfg(test)]
    pub fn shows(&self, tab: u64) -> bool { self.live.contains_key(&tab) }
    pub fn keep(&mut self, tabs: &[u64]) { self.live.retain(|k, _| tabs.contains(k)); self.web.retain(|k, w| { w.pace(); tabs.contains(k) }); crate::web_view::rest_old(&mut self.web); self.svg.retain(|k, _| tabs.contains(k)); }
}

/// The engines for Markdown and PDF run in processes of their own, which are this program.
pub const ENGINE: &str = "--preview-engine";
fn engine() -> relay_preview::Place { place(&[]) }
pub fn place(more: &[&str]) -> relay_preview::Place {
    if cfg!(test) { return relay_preview::Place::Thread; }
    // Works even after an update has replaced the file.
    let program = if cfg!(target_os = "linux") { "/proc/self/exe".into() } else { std::env::current_exe().unwrap_or_else(|_| "relay".into()) };
    relay_preview::Place::Process(program, std::iter::once(&ENGINE).chain(more).map(|a| a.to_string()).collect())
}

/// Reads files of the document's own machine, inside its folder only.
pub fn fetcher(m: Arc<dyn Machine>, root: String, rt: tokio::runtime::Handle) -> Fetch {
    fetch_with(rt, move |p| { let (m, root) = (m.clone(), root.clone()); async move {
        // Judged by its name first: with some, already looking for the file would tell others about it.
        let p = path::from_address(&p, m.id().is_windows()).filter(|p| path::is_within(p, &root))?;
        Some(m.read_below(&root, &p, MAX_RESOURCE).await.ok()?.1)
    } })
}

/// The same for pages with scripts, which could show or pass on what they read:
/// nothing hidden, no keys, and without consent only the page's own folder.
/// `wanted` is told of files that exist elsewhere below `root`.
pub fn page_fetcher(m: Arc<dyn Machine>, root: String, near: String, all: bool, rt: tokio::runtime::Handle, wanted: impl Fn(String) + Send + Sync + 'static) -> Fetch {
    let wanted = Arc::new(wanted);
    fetch_with(rt, move |p| {
        let (m, root, near, wanted) = (m.clone(), root.clone(), near.clone(), wanted.clone());
        async move {
            let p = path::from_address(&p, m.id().is_windows())?;
            // In a home folder, or above, only what is right beside the page.
            let broad = m.home().await.is_ok_and(|h| path::is_within(&h, &near));
            let beside = |p: &str, near: &str| path::is_within(p, near) && (!broad || path::parent(p) == Some(near));
            if !all && !beside(&p, &near) {
                // Folders are asked for by mistake only.
                if path::is_within(&p, &root) && m.stat(&p).await.is_ok_and(|s| s.kind == relay_core::machine::Kind::File) { wanted(p); }
                return None;
            }
            let base = if all { root } else { near };
            let (real, data) = m.read_below(&base, &p, MAX_RESOURCE).await.ok()?;
            // Judged by where links have led. What contains the page itself is no secret to it.
            let base = m.canonicalize(&base).await.ok()?;
            if !all && !beside(&real, &base) { return None; }
            (!private(path::relative(&real, &base))).then_some(data)
        }
    })
}

/// Whether a file is likely to hold secrets, by its name.
fn private(p: &str) -> bool {
    let name = path::name(p).to_lowercase();
    p.split('/').any(|c| c.starts_with('.'))
        || matches!(path::extension(&name), "pem" | "key" | "p12" | "pfx" | "p8" | "kdbx" | "kdb" | "jks" | "keystore" | "ppk" | "ovpn" | "asc" | "gpg" | "tfstate" | "tfvars" | "env" | "htpasswd")
        || ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "credentials", "secrets"].iter().any(|n| name == *n || name.starts_with(&format!("{n}.")) || name.starts_with(&format!("{n}_")))
}

fn fetch_with<T: Future<Output = Option<Vec<u8>>> + Send + 'static>(rt: tokio::runtime::Handle, load: impl Fn(String) -> T + Send + Sync + 'static) -> Fetch {
    Arc::new(move |p, reply| {
        let load = load(p);
        rt.spawn(async move {
            let r = load.await;
            let _ = tokio::task::spawn_blocking(move || reply(r)).await;
        });
    })
}

pub fn show(a: &mut App, ui: &mut Ui, tab: u64, doc: DocId) {
    if a.docs.get(&doc).is_some_and(|d| crate::latex::is_latex(&d.d)) { return crate::latex::show(a, ui, tab, doc); }
    if a.docs.get(&doc).is_some_and(|d| is_svg(&d.d)) { return if a.is_placeholder(doc) { } else { crate::picture::show_svg(a, ui, tab, doc) }; }
    // A restored tab may still be waiting for its content.
    if a.is_placeholder(doc) { return; }
    let html = a.docs.get(&doc).is_some_and(|d| is_html(&d.d) && !is_markdown(&d.d));
    if html && a.previews.missing.as_ref() != Some(&a.settings.preview_browser) { return crate::web_view::show(a, ui, tab, doc); }
    let t = a.theme.clone();
    if html {
        let f = ui.available_rect_before_wrap();
        let (note, rest) = f.split_top_bottom_at_y(f.min.y + 24.0);
        crate::viewer::bar(ui, note, |ui| { ui.label(RichText::new("Scripts do not run: no Chromium, Chrome, Edge or Brave was found. One can be chosen in the settings.").size(11.5).color(t.modified)); });
        ui.advance_cursor_after_rect(note);
        ui.set_clip_rect(rest);
    }
    let hex = |c: Color32| format!("rgb({},{},{})", c.r(), c.g(), c.b());
    let style = Style { background: hex(t.editor), text: hex(t.text), muted: hex(t.muted), accent: hex(t.style("link")), raised: hex(if t.dark { t.raised } else { t.sidebar }), border: hex(t.border.lerp_to_gamma(t.muted, 0.3)), dark: t.dark };
    let Some(d) = a.docs.get(&doc) else { return };
    let at = d.d.location.clone();
    let (version, text) = (d.d.buffer.version, || d.d.buffer.text());
    if a.previews.live.get(&tab).is_none_or(|l| l.doc != doc) {
        let l = at.clone().unwrap_or_else(|| Location::local("/nowhere/file"));
        let root = a.ws.root_of(&l).or_else(|| l.parent()).unwrap_or_else(|| l.clone());
        let post = a.poster();
        let fetch = if at.is_some() { fetcher(a.engine.machine(&l.machine), root.path, a.engine.rt.handle().clone()) } else { Arc::new(|_: String, r: relay_preview::Reply| r(None)) as Fetch };
        let engine = Preview::new(engine(), fetch, move |e| post(Box::new(move |a| on_event(a, tab, e))));
        a.previews.live.insert(tab, Live { engine, doc, loaded: None, size: None, frame: None, scroll: Vec2::ZERO, target: Vec2::ZERO, content: Vec2::ZERO, error: None });
    }
    let (md, p) = (is_markdown(&a.docs[&doc].d), at.as_ref().map_or("/nowhere/file".to_owned(), |l| l.path.clone()));
    let full = ui.available_rect_before_wrap();
    let r = ui.interact(full, ui.scope_id().with("preview"), Sense::click());
    ui.painter().rect_filled(full, 0.0, if md { t.editor } else { Color32::WHITE });
    let l = a.previews.live.get_mut(&tab).unwrap();
    if l.loaded.as_ref() != Some(&(version, style.clone())) {
        if md { l.engine.load_markdown(text(), &p, &style) } else { l.engine.load_html(text(), &p) }
        l.loaded = Some((version, style));
        l.error = None;
    }
    let scale = ui.ctx().pixels_per_point();
    let size = Size { width: (full.width() * scale) as u32, height: (full.height() * scale) as u32, scale };
    if l.size != Some(size) && size.width > 0 && size.height > 0 { l.engine.resize(size); l.size = Some(size); }
    if let Some(f) = &l.frame {
        let s = f.resolution_vec2() / scale;
        // Shift the last frame while the next one is being drawn.
        let off = l.scroll - l.target;
        ui.painter().with_clip_rect(full).image(f.id(), Rect::from_min_size(full.min + off, s), Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
    }
    if let Some(e) = &l.error { ui.put(full, egui::Label::new(RichText::new(e).color(t.deleted))); }
    // Rounding to whole pixels must not make a page scroll by a fraction.
    let max = (l.content - full.size() - Vec2::splat(1.0)).max(Vec2::ZERO).ceil();
    let mut to = l.target.min(max);
    if r.contains_pointer() { to = (to - ui.input(|i| i.smooth_scroll_delta)).clamp(Vec2::ZERO, max); }
    let bar = Color32::from_gray(128);
    for axis in 0..2 {
        if max[axis] <= 0.0 { continue; }
        let (len, across) = (full.size()[axis], 1 - axis);
        let thumb = (len * len / l.content[axis]).max(24.0);
        let mut min = full.min;
        min[axis] += (len - thumb) * to[axis] / max[axis];
        min[across] = full.max[across] - 9.0;
        let mut size = Vec2::splat(9.0);
        size[axis] = thumb;
        let hit = Rect::from_min_size(min, size);
        let b = ui.interact(hit, ui.scope_id().with(("bar", axis)), Sense::drag());
        if b.dragged() { to[axis] = (to[axis] + b.drag_delta()[axis] * max[axis] / (len - thumb).max(1.0)).clamp(0.0, max[axis]); }
        ui.painter().rect_filled(hit.shrink(2.0), 2.5, bar.gamma_multiply(if b.hovered() || b.dragged() { 0.9 } else { 0.5 }));
    }
    if to != l.target { l.target = to; l.engine.scroll_to(to.x, to.y); ui.ctx().request_repaint(); }
    if r.clicked() && let Some(q) = r.interact_pointer_pos() { l.engine.click(q.x - full.min.x, q.y - full.min.y); }
}

fn on_event(a: &mut App, tab: u64, e: Event) {
    let ctx = a.ctx.clone();
    let Some(l) = a.previews.live.get_mut(&tab) else { return };
    match e {
        Event::Frame { width, height, rgba, scroll, content } => {
            let img = egui::ColorImage::from_rgba_premultiplied([width as usize, height as usize], &rgba);
            match &mut l.frame { Some(f) => f.set(img, Default::default()), None => l.frame = Some(ctx.load_texture("preview", img, Default::default())) }
            // A `#link` moves the page without being asked to.
            let scroll = Vec2::from(scroll);
            if (l.scroll - l.target).length() < 0.5 { l.target = scroll; }
            (l.scroll, l.content) = (scroll, Vec2::from(content));
        }
        Event::Failed(e) => { l.error = Some(e); l.frame = None; }
        Event::Link(u) => {
            let base = a.docs.get(&l.doc).and_then(|d| d.d.location.as_ref()?.parent());
            // An address without a scheme leads to the network too.
            let u = if u.starts_with("//") { format!("https:{u}") } else { u };
            if u.starts_with("https://") || u.starts_with("http://") || u.starts_with("mailto:") {
                let text = format!("Open this address in your browser?\n\n{u}");
                a.confirm("Open link?", text, "Open", move |a| a.ctx.open_url(egui::OpenUrl::new_tab(u)));
            } else if let Some(b) = base && !u.contains(':') {
                let p = u.split(['#', '?']).next().unwrap_or("").replace("%20", " ");
                let to = path::from_address(&if p.starts_with('/') { p } else { path::join(&b.path, &p) }, b.machine.is_windows());
                if let Some(to) = to { a.open(Location::new(b.machine, to)); }
            }
        }
    }
}
