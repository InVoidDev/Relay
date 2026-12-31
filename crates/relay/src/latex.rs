//! The LaTeX side of the preview: compiles in the background and shows pages.

use crate::app::{App, DocId};
use crate::icons::{self, Icon};
use crate::theme::Theme;
use egui::{Align, Color32, Key, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2, pos2, vec2};
use relay_core::document::Document;
use relay_core::latex::{self, Output, Problem, Refusal, Unsaved, Workdir};
use relay_core::{Location, MachineId, path};
use relay_preview::pdf::{Pages, PdfEvent};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Typing must pause this long before the document is compiled again.
const PAUSE: Duration = Duration::from_millis(600);
/// Logical pixels per point at 100 %.
const FULL: f32 = 96.0 / 72.0;
const GAP: f32 = 12.0;

struct Live {
    doc: DocId,
    machine: MachineId,
    pages: Pages,
    /// Absent while a compilation uses it.
    work: Option<Workdir>,
    /// For cleaning up when a compilation is still running.
    dir: Option<String>,
    running: Option<watch::Sender<bool>>,
    /// State of the sources: last seen, since when, and last compiled.
    seen: (u64, Instant),
    compiled: Option<u64>,
    consent: bool,
    message: Option<(String, bool)>,
    problems: Vec<Problem>,
    expanded: bool,
    version: u64,
    sizes: Vec<(f32, f32)>,
    drawn: HashMap<usize, Drawn>,
    asked: (u64, Vec<(usize, f32)>),
    /// Pixels per point; `None` fits the width.
    zoom: Option<f32>,
    offset: Vec2,
    jump: Option<Vec2>,
}
struct Drawn { version: u64, scale: f32, image: egui::TextureHandle }

/// Running previews by tab.
#[derive(Default)]
pub struct Previews { live: HashMap<u64, Live>, changes: u64 }

fn ext(p: &str) -> String { path::extension(p).to_lowercase() }
pub fn is_latex(d: &Document) -> bool { d.location.as_ref().is_some_and(|l| matches!(ext(&l.path).as_str(), "tex" | "ltx" | "latex")) || d.syntax == "LaTeX" }
fn is_source(p: &str) -> bool { matches!(ext(p).as_str(), "tex" | "ltx" | "latex" | "bib" | "sty" | "cls" | "bst" | "tikz" | "bbx" | "cbx" | "def") }

impl Previews {
    /// A file was saved or changed outside.
    pub fn invalidate(&mut self) { self.changes += 1; }
    /// Ends previews whose tab no longer shows one.
    pub fn keep(&mut self, engine: &relay_core::engine::Engine, tabs: &[u64]) {
        self.live.retain(|k, l| {
            let stay = tabs.contains(k);
            // A running compilation notices, and cleans up itself.
            if stay { return true; }
            if let Some(c) = &l.running { c.send_replace(true); }
            if let Some(w) = l.work.take() { engine.rt.spawn(w.remove()); }
            false
        });
    }
    /// Removes all temporary folders before the application ends.
    pub fn shutdown(&mut self, engine: &relay_core::engine::Engine) {
        let all: Vec<_> = self.live.drain().filter_map(|(_, l)| { if let Some(c) = &l.running { c.send_replace(true); } Some((engine.machine(&l.machine), l.dir?)) }).collect();
        if all.is_empty() { return; }
        let clean = futures::future::join_all(all.into_iter().map(|(m, d)| async move { let _ = m.remove_tree(&d).await; }));
        engine.rt.block_on(async { let _ = tokio::time::timeout(Duration::from_secs(2), clean).await; });
    }
}

/// Changes whenever a source open in the editor, or a saved file, does.
fn state(a: &App, m: &MachineId) -> u64 {
    let mut h = DefaultHasher::new();
    (a.latex.changes, a.engine.state(m).online()).hash(&mut h);
    for (id, d) in &a.docs { if let Some(l) = d.d.location.as_ref().filter(|l| l.machine == *m && is_source(&l.path)) { (id, &l.path, d.d.buffer.version).hash(&mut h); } }
    h.finish()
}

fn compile(a: &mut App, tab: u64, at: &Location) {
    let unsaved: Unsaved = a.docs.values().filter_map(|d| { let l = d.d.location.as_ref()?; (l.machine == at.machine && is_source(&l.path) && d.d.buffer.modified()).then(|| (l.path.clone(), d.d.buffer.text())) }).collect();
    let top = a.ws.root_of(at).or_else(|| at.parent()).map_or_else(|| "/".into(), |l| l.path);
    let (m, file) = (a.engine.machine(&at.machine), at.path.clone());
    let now = state(a, &at.machine);
    let l = a.latex.live.get_mut(&tab).unwrap();
    let (cancel, cancelled) = watch::channel(false);
    (l.running, l.compiled) = (Some(cancel), Some(now));
    let (work, consent) = (l.work.take(), l.consent);
    let post = a.poster();
    a.task(async move {
        let mut w = match work { Some(w) if !w.is_gone().await => w, _ => Workdir::new(m.clone()).await? };
        let dir = w.path().to_owned();
        post(Box::new(move |a| if let Some(l) = a.latex.live.get_mut(&tab) { l.dir = Some(dir) }));
        let main = latex::main_document(&*m, &file, &unsaved, &top).await;
        let r = latex::compile(&mut w, &main, &unsaved, consent, cancelled).await;
        Ok::<_, relay_core::FsError>((w, r))
    }, move |a, r| {
        let machine = a.latex.live.get(&tab).map(|l| if l.machine.is_local() { "this computer".into() } else { a.engine.title(&l.machine) });
        let Some((l, machine)) = a.latex.live.get_mut(&tab).zip(machine) else {
            if let Ok((w, _)) = r { a.engine.rt.spawn(w.remove()); }
            return;
        };
        l.running = None;
        let r = match r { Ok((w, r)) => { l.work = Some(w); r } Err(e) => Err(e.into()) };
        l.message = None;
        match r {
            Ok(Output { pdf, problems, .. }) => {
                l.problems = problems;
                for p in &mut l.problems { p.text = p.text.replace("this machine", &machine); }
                if let Some(p) = pdf { l.version += 1; l.pages.load(l.version, p); }
            }
            Err(Refusal::NeedsConsent) => l.message = Some((format!("This document uses LuaLaTeX. Its code could read, change and delete your files on {machine}. Continue only if you trust the document."), true)),
            Err(Refusal::Missing(t)) => l.message = Some((t.replace("this machine", &machine), false)),
            Err(Refusal::Cancelled) => {}
            Err(Refusal::Fs(relay_core::FsError::Disconnected)) => l.compiled = None,
            Err(Refusal::Fs(e)) => {
                l.message = Some((format!("The preview could not be made: {e}"), false));
                // The temporary folder may be gone; the next attempt makes a new one.
                if let Some(w) = l.work.take() { a.engine.rt.spawn(w.remove()); }
            }
        }
    });
}

fn on_event(a: &mut App, tab: u64, e: PdfEvent) {
    let ctx = a.ctx.clone();
    let Some(l) = a.latex.live.get_mut(&tab) else { return };
    match e {
        PdfEvent::Loaded { version, pages } if version == l.version => { l.sizes = pages; l.asked.0 = 0; l.drawn.retain(|p, _| *p < l.sizes.len()); }
        PdfEvent::Page { version, page, scale, width, height, rgba } if version == l.version => {
            let img = egui::ColorImage::from_rgba_premultiplied([width as usize, height as usize], &rgba);
            l.drawn.insert(page, Drawn { version, scale, image: ctx.load_texture("page", img, Default::default()) });
        }
        PdfEvent::Failed { version, error } if version == l.version => l.message = Some((error, false)),
        _ => {}
    }
}

pub fn show(a: &mut App, ui: &mut Ui, tab: u64, doc: DocId) {
    let t = a.theme.clone();
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let Some(at) = a.docs.get(&doc).and_then(|d| d.d.location.clone()) else { return hint(ui, full, &t, "Save the document to preview it.", None).unwrap_or(()) };
    if a.latex.live.get(&tab).is_none_or(|l| l.doc != doc || l.machine != at.machine) {
        let post = a.poster();
        let pages = Pages::new(move |e| post(Box::new(move |a| on_event(a, tab, e))));
        let keep: Vec<u64> = a.latex.live.keys().copied().filter(|k| *k != tab).collect();
        let engine = a.engine.clone();
        a.latex.keep(&engine, &keep);
        a.latex.live.insert(tab, Live {
            doc, machine: at.machine.clone(), pages, work: None, dir: None, running: None, seen: (0, Instant::now() - PAUSE), compiled: None, consent: false, message: None,
            problems: vec![], expanded: false, version: 0, sizes: vec![], drawn: HashMap::new(), asked: (0, vec![]), zoom: None, offset: Vec2::ZERO, jump: None,
        });
    }
    // Compile when the sources rest; one compilation at a time.
    let online = a.engine.state(&at.machine).online();
    let ready = !a.is_placeholder(doc);
    let now = state(a, &at.machine);
    let l = a.latex.live.get_mut(&tab).unwrap();
    if l.seen.0 != now { l.seen = (now, if l.compiled.is_none() { Instant::now() - PAUSE } else { Instant::now() }); }
    if online && ready && l.running.is_none() && l.compiled != Some(now) {
        let rest = l.seen.1.elapsed();
        if rest >= PAUSE { compile(a, tab, &at); } else { ui.ctx().request_repaint_after(PAUSE - rest); }
    }

    let bar = Rect::from_min_size(full.min, vec2(full.width(), 28.0));
    let mut body = Rect::from_min_max(pos2(full.min.x, bar.max.y), full.max);
    let l = a.latex.live.get_mut(&tab).unwrap();
    let z = body.width() - 2.0 * GAP;
    let widest = l.sizes.iter().map(|s| s.0).fold(1.0, f32::max);
    let fit = (z / widest).clamp(0.1, 6.0);
    let zoom = l.zoom.unwrap_or(fit);
    let tops: Vec<f32> = l.sizes.iter().scan(GAP, |y, s| { let at = *y; *y += (s.1 * zoom).round() + GAP; Some(at) }).collect();
    let current = tops.iter().rposition(|y| *y <= l.offset.y + body.height() / 3.0).unwrap_or(0);
    let mut change = None;
    ui.scope_builder(UiBuilder::new().max_rect(bar.shrink2(vec2(6.0, 0.0))).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        if !l.sizes.is_empty() {
            if icons::button(ui, Icon::ChevronUp, t.muted, "Previous page").clicked() { l.jump = Some(vec2(l.offset.x, tops[current.saturating_sub(1)] - GAP)); }
            if icons::button(ui, Icon::ChevronDown, t.muted, "Next page").clicked() { l.jump = Some(vec2(l.offset.x, tops[(current + 1).min(tops.len() - 1)] - GAP)); }
            ui.label(RichText::new(format!("{} / {}", current + 1, tops.len())).size(11.5).color(t.muted));
            ui.add_space(8.0);
            if icons::button(ui, Icon::Minus, t.muted, "Smaller").clicked() { change = Some(zoom / 1.2); }
            if ui.add(egui::Button::new(RichText::new(format!("{:.0} %", zoom / FULL * 100.0)).size(11.5).color(t.muted)).frame(false)).on_hover_text("Original size").clicked() { change = Some(FULL); }
            if icons::button(ui, Icon::Plus, t.muted, "Larger").clicked() { change = Some(zoom * 1.2); }
            if icons::button(ui, Icon::Width, if l.zoom.is_none() { t.accent } else { t.muted }, "Fit the width").clicked() { l.zoom = None; l.jump = Some(vec2(0.0, l.offset.y * fit / zoom)); }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if l.running.is_some() {
                if icons::button(ui, Icon::Close, t.muted, "Stop compiling").clicked() && let Some(c) = &l.running { c.send_replace(true); }
                ui.label(RichText::new("Compiling…").size(11.5).color(t.modified));
            } else if icons::button(ui, Icon::Refresh, t.muted, "Compile again").clicked() { l.compiled = None; l.seen.0 = 0; }
            let (e, w) = (l.problems.iter().filter(|p| p.error).count(), l.problems.iter().filter(|p| !p.error).count());
            if e + w > 0 {
                let count = |n: usize, s: &str| format!("{n} {s}{}", if n == 1 { "" } else { "s" });
                let text = if e > 0 { count(e, "error") } else { count(w, "warning") };
                if ui.add(egui::Button::new(RichText::new(text).size(11.5).color(if e > 0 { t.deleted } else { t.modified })).frame(false)).on_hover_text("Show or hide messages").clicked() { l.expanded ^= true; }
            }
        });
    });

    // Messages below the pages: the first error, or all on request.
    let mut open = None;
    let first_only = !l.expanded && l.problems.first().is_some_and(|p| p.error);
    if !l.problems.is_empty() && (l.expanded || first_only) {
        let font = egui::FontId::proportional(12.0);
        let rows: Vec<_> = l.problems.iter().take(if first_only { 1 } else { usize::MAX }).map(|p| {
            let place = p.at.as_ref().map(|(f, n)| format!("{}{}   ", path::name(f), n.map(|n| format!(":{n}")).unwrap_or_default())).unwrap_or_default();
            let mut job = egui::text::LayoutJob::single_section(place, egui::TextFormat::simple(font.clone(), t.muted));
            job.append(&p.text, 0.0, egui::TextFormat::simple(font.clone(), t.text));
            job.wrap.max_width = (body.width() - 44.0).max(80.0);
            (p, ui.painter().layout_job(job))
        }).collect();
        let h = (rows.iter().map(|r| r.1.size().y + 6.0).sum::<f32>() + 10.0).min(body.height() * 0.4);
        let r = Rect::from_min_max(pos2(body.min.x, body.max.y - h), body.max);
        body.max.y = r.min.y;
        ui.painter().rect_filled(r, 0.0, t.raised);
        ui.scope_builder(UiBuilder::new().max_rect(r.shrink2(vec2(6.0, 5.0))), |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical().id_salt("problems").auto_shrink(false).show(ui, |ui| for (p, g) in rows {
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), g.size().y + 6.0), Sense::click());
                if resp.hovered() { ui.painter().rect_filled(r, 3.0, t.selected); }
                ui.painter().circle_filled(r.left_top() + vec2(8.0, 11.0), 3.0, if p.error { t.deleted } else { t.modified });
                ui.painter().galley(r.left_top() + vec2(18.0, 3.0), g, t.text);
                if resp.clicked() { match &p.at { Some((f, n)) => open = Some((f.clone(), *n)), None => l.expanded ^= true } }
            });
        });
    }

    let message = if !online { Some((format!("{} is not connected. The preview continues after reconnecting.", a.engine.title(&at.machine)), None)) } else { l.message.clone().map(|(m, consent)| (m, consent.then_some("Trust and Run"))) };
    if let Some((text, button)) = message.filter(|m| l.sizes.is_empty() || m.1.is_some() || l.message.is_some()) {
        if hint(ui, body, &t, &text, button).is_some() { l.consent = true; l.compiled = None; l.seen.0 = 0; }
    } else if l.sizes.is_empty() {
        let text = if l.running.is_some() || l.compiled.is_none() { "Compiling…" } else if l.problems.iter().any(|p| p.error) { "The document could not be compiled." } else { "" };
        hint(ui, body, &t, text, None);
    } else {
        pages(ui, l, body, &t, zoom, &tops, widest, &mut change);
    }
    if let Some(n) = change {
        let n = n.clamp(0.15 * FULL, 6.0 * FULL);
        // Keep the middle of the view where it is.
        let half = body.size() / 2.0;
        l.jump = Some((l.offset + half) * (n / zoom) - half);
        l.zoom = Some(n);
        ui.ctx().request_repaint();
    }
    if let Some((f, n)) = open { a.open_at(Location::new(at.machine, f), n.map(|n| n.saturating_sub(1))); }
}

#[allow(clippy::too_many_arguments)]
fn pages(ui: &mut Ui, l: &mut Live, body: Rect, t: &Theme, zoom: f32, tops: &[f32], widest: f32, change: &mut Option<f32>) {
    let ppp = ui.ctx().pixels_per_point();
    let size = vec2((widest * zoom + 2.0 * GAP).max(body.width()), tops.last().zip(l.sizes.last()).map_or(0.0, |(y, s)| y + s.1 * zoom + GAP));
    let id = ui.scope_id().with("pages");
    let resp = ui.interact(body, id, Sense::click());
    if resp.clicked() { resp.request_focus(); }
    if resp.has_focus() {
        let k = |k| ui.input(|i| i.key_pressed(k));
        let by = if k(Key::PageDown) { body.height() * 0.9 } else if k(Key::PageUp) { -body.height() * 0.9 } else if k(Key::Home) { -size.y } else if k(Key::End) { size.y } else { 0.0 };
        if by != 0.0 { l.jump = Some(l.offset + vec2(0.0, by)); }
    }
    if ui.rect_contains_pointer(body) { let d = ui.input(|i| i.zoom_delta()); if d != 1.0 { *change = Some(zoom * d); } }
    let mut wanted: Vec<usize> = Vec::new();
    ui.scope_builder(UiBuilder::new().max_rect(body).id_salt("scroll"), |ui| {
        let mut s = egui::ScrollArea::both().auto_shrink(false);
        if let Some(j) = l.jump.take() { let max = (size - body.size()).max(Vec2::ZERO); s = s.scroll_offset(j.clamp(Vec2::ZERO, max)); }
        let out = s.show_viewport(ui, |ui, view| {
            ui.set_min_size(size);
            let origin = ui.min_rect().min;
            for (i, (w, h)) in l.sizes.iter().enumerate() {
                let (w, h) = ((w * zoom).round(), (h * zoom).round());
                if tops[i] > view.max.y || tops[i] + h < view.min.y { continue; }
                wanted.push(i);
                // On whole pixels, so that text stays sharp.
                let min = origin + vec2(((size.x - w) / 2.0).max(GAP), tops[i]);
                let r = Rect::from_min_size(pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp), vec2(w, h));
                ui.painter().rect_filled(r, 0.0, Color32::WHITE);
                // An older picture stands in until the new one is ready.
                if let Some(d) = l.drawn.get(&i) { ui.painter().image(d.image.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE); }
                ui.painter().rect_stroke(r, 0.0, egui::Stroke::new(1.0, t.border), egui::StrokeKind::Outside);
            }
        });
        l.offset = out.state.clamped_offset();
    });
    // Neighbours are prepared, so that scrolling does not show blank pages.
    if let (Some(a), Some(b)) = (wanted.first().copied(), wanted.last().copied()) {
        if b + 1 < l.sizes.len() { wanted.push(b + 1); }
        if a > 0 { wanted.push(a - 1); }
    }
    let near: HashSet<usize> = wanted.iter().copied().collect();
    l.drawn.retain(|p, _| near.contains(p));
    let scale = zoom * ppp;
    let missing: Vec<(usize, f32)> = wanted.into_iter().filter(|p| l.drawn.get(p).is_none_or(|d| d.version != l.version || d.scale != scale)).map(|p| (p, scale)).collect();
    if l.asked.0 != l.version || !missing.iter().all(|m| l.asked.1.contains(m)) { l.pages.want(missing.clone()); l.asked = (l.version, missing); }
}

/// A centred message with an optional button; answers whether it was pressed.
fn hint(ui: &mut Ui, r: Rect, t: &Theme, text: &str, button: Option<&str>) -> Option<()> {
    let mut hit = None;
    let area = Rect::from_center_size(r.center(), vec2((r.width() - 40.0).clamp(60.0, 420.0), (r.height() - 20.0).clamp(40.0, 200.0)));
    ui.scope_builder(UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Center)), |ui| {
        ui.add(egui::Label::new(RichText::new(text).color(t.muted)).wrap().selectable(true));
        ui.add_space(8.0);
        if let Some(b) = button && ui.button(b).clicked() { hit = Some(()); }
    });
    hit
}

#[cfg(test)]
impl Previews {
    /// Page count, problems and message of a finished preview.
    pub fn result(&self, tab: u64) -> Option<(usize, Vec<String>, Option<String>)> {
        let l = self.live.get(&tab).filter(|l| l.running.is_none() && l.compiled == Some(l.seen.0) && (l.version == 0 || !l.drawn.is_empty() && l.drawn.values().all(|d| d.version == l.version)))?;
        Some((l.sizes.len(), l.problems.iter().map(|p| p.text.clone()).collect(), l.message.clone().map(|m| m.0)))
    }
    pub fn folder(&self, tab: u64) -> Option<String> { self.live.get(&tab)?.dir.clone() }
}
