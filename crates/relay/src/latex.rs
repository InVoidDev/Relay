//! The LaTeX side of the preview: compiles in the background and shows pages.

use crate::app::{App, DocId};
use crate::icons::{self, Icon};
use crate::theme::Theme;
use crate::pages::{Fit, PageView};
use egui::{Align, Layout, Rect, RichText, Sense, Ui, UiBuilder, pos2, vec2};
use relay_core::document::Document;
use relay_core::latex::{self, Output, Problem, Reach, Refusal, Unsaved, Workdir};
use relay_core::{Location, MachineId, path};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Typing must pause this long before the document is compiled again.
const PAUSE: Duration = Duration::from_millis(600);

struct Live {
    doc: DocId,
    machine: MachineId,
    pages: PageView,
    /// Absent while a compilation uses it.
    work: Option<Workdir>,
    /// For cleaning up when a compilation is still running.
    dir: Option<String>,
    running: Option<watch::Sender<bool>>,
    /// State of the sources: last seen, since when, and last compiled.
    seen: (u64, Instant),
    compiled: Option<u64>,
    /// Whether LuaLaTeX may run.
    lua: bool,
    /// Whether TeX could see only the document's folder when it last ran.
    confined: Option<bool>,
    message: Option<(String, Option<Wish>)>,
    problems: Vec<Problem>,
    expanded: bool,
}

/// What the user is asked to allow. Files outside of a folder are allowed for
/// all its documents; what LuaLaTeX can do, only while the preview is open.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Wish { Lua, Outside }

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
    pub fn trusts_any(&self) -> bool { self.live.values().any(|l| l.lua) }
    /// Takes back what was allowed for as long as a preview is open.
    pub fn distrust(&mut self, m: Option<&MachineId>) {
        for l in self.live.values_mut().filter(|l| m.is_none_or(|m| l.machine == *m)) {
            if let Some(c) = &l.running { c.send_replace(true); }
            (l.lua, l.compiled, l.seen.0) = (false, None, 0);
        }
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

/// The folder a document belongs to as a whole, and the one it is in.
fn scope(a: &App, at: &Location) -> (Location, Location) {
    let near = at.parent().unwrap_or_else(|| Location::new(at.machine.clone(), "/"));
    (a.ws.root_of(at).filter(|r| at.is_within(r)).unwrap_or_else(|| near.clone()), near)
}

fn compile(a: &mut App, tab: u64, at: &Location) {
    let unsaved: Unsaved = a.docs.values().filter_map(|d| { let l = d.d.location.as_ref()?; (l.machine == at.machine && is_source(&l.path) && d.d.buffer.modified()).then(|| (l.path.clone(), d.d.buffer.text())) }).collect();
    let (top, near) = scope(a, at);
    let allowed = a.trusts("latex", &top, &[]);
    let (m, file) = (a.engine.machine(&at.machine), at.path.clone());
    let now = state(a, &at.machine);
    let l = a.latex.live.get_mut(&tab).unwrap();
    let (cancel, cancelled) = watch::channel(false);
    (l.running, l.compiled) = (Some(cancel), Some(now));
    let (work, lua) = (l.work.take(), l.lua);
    let post = a.poster();
    a.task(async move {
        let mut w = match work { Some(w) if !w.is_gone().await => w, _ => Workdir::new(m.clone()).await? };
        let dir = w.path().to_owned();
        post(Box::new(move |a| if let Some(l) = a.latex.live.get_mut(&tab) { l.dir = Some(dir) }));
        let main = latex::main_document(&*m, &file, &unsaved, &top.path).await;
        // A home folder holds far more than what belongs to a document.
        let root = if m.home().await.is_ok_and(|h| path::is_within(&h, &top.path)) { near.path } else { top.path };
        let r = latex::compile(&mut w, &main, &unsaved, &Reach { root, lua, outside: allowed }, cancelled).await;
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
            Ok(Output { pdf, problems, confined, .. }) => {
                l.confined = Some(confined);
                l.problems = problems;
                for p in &mut l.problems { p.text = p.text.replace("this machine", &machine); }
                if let Some(p) = pdf { l.pages.load(std::sync::Arc::new(p), ""); }
            }
            Err(Refusal::NeedsConsent) => l.message = Some((format!("This document uses LuaLaTeX. Its code could read, change and delete your files on {machine}. Continue only if you trust the document."), Some(Wish::Lua))),
            Err(Refusal::Outside(files)) => {
                let why = if files.is_empty() { format!("Nothing on {machine} confines LaTeX, so a document could read any of your files there. On Linux, Bubblewrap would (install “bubblewrap” there).") } else { format!("This document uses files outside of its folder:\n{}", files.join("\n")) };
                l.message = Some((format!("{why}\nAllow this for documents in this folder only if you trust them."), Some(Wish::Outside)));
            }
            Err(Refusal::Missing(t)) => l.message = Some((t.replace("this machine", &machine), None)),
            Err(Refusal::Cancelled) => {}
            Err(Refusal::Fs(relay_core::FsError::Disconnected)) => l.compiled = None,
            Err(Refusal::Fs(e)) => {
                l.message = Some((format!("The preview could not be made: {e}"), None));
                // The temporary folder may be gone; the next attempt makes a new one.
                if let Some(w) = l.work.take() { a.engine.rt.spawn(w.remove()); }
            }
        }
    });
}

pub fn show(a: &mut App, ui: &mut Ui, tab: u64, doc: DocId) {
    let t = a.theme.clone();
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let Some(at) = a.docs.get(&doc).and_then(|d| d.d.location.clone()) else { return hint(ui, full, &t, "Save the document to preview it.", None).unwrap_or(()) };
    if a.latex.live.get(&tab).is_none_or(|l| l.doc != doc || l.machine != at.machine) {
        let post = a.poster();
        let pages = PageView::new(move |e| post(Box::new(move |a: &mut App| {
            let ctx = a.ctx.clone();
            if let Some(l) = a.latex.live.get_mut(&tab) { l.pages.event(&ctx, e); if let Some((e, _)) = l.pages.error.take() { l.message = Some((e, None)); } }
        })), Fit::Width);
        let keep: Vec<u64> = a.latex.live.keys().copied().filter(|k| *k != tab).collect();
        let engine = a.engine.clone();
        a.latex.keep(&engine, &keep);
        a.latex.live.insert(tab, Live {
            doc, machine: at.machine.clone(), pages, work: None, dir: None, running: None, seen: (0, Instant::now() - PAUSE), compiled: None, lua: false, confined: None, message: None,
            problems: vec![], expanded: false,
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
    let layout = l.pages.layout(body.size());
    ui.scope_builder(UiBuilder::new().max_rect(bar.shrink2(vec2(6.0, 0.0))).layout(Layout::left_to_right(Align::Center)), |ui| {
        l.pages.bar(ui, &t, &layout);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if l.running.is_some() {
                if icons::button(ui, Icon::Close, t.muted, "Stop compiling").clicked() && let Some(c) = &l.running { c.send_replace(true); }
                ui.label(RichText::new("Compiling…").size(11.5).color(t.modified));
            } else if icons::button(ui, Icon::Refresh, t.muted, "Compile again").clicked() { l.compiled = None; l.seen.0 = 0; }
            if l.confined == Some(false) { ui.label(RichText::new("Not confined").size(11.5).color(t.muted)).on_hover_text("You have allowed this document to run where LaTeX can read all of your files."); }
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

    let message = if !online { Some((format!("{} is not connected. The preview continues after reconnecting.", a.engine.title(&at.machine)), None)) } else { l.message.clone().map(|(m, wish)| (m, wish.map(|w| match w { Wish::Lua => "Trust and Run", Wish::Outside => "Allow for This Folder" }))) };
    if let Some((text, button)) = message.filter(|m| l.pages.is_empty() || m.1.is_some() || l.message.is_some()) {
        if hint(ui, body, &t, &text, button).is_some() {
            let wish = l.message.as_ref().and_then(|m| m.1);
            l.lua |= wish == Some(Wish::Lua);
            (l.compiled, l.seen.0) = (None, 0);
            if wish == Some(Wish::Outside) { let top = scope(a, &at).0; a.trust("latex", top, vec![]); }
        }
    } else if l.pages.is_empty() {
        let text = if l.running.is_some() || l.compiled.is_none() { "Compiling…" } else if l.problems.iter().any(|p| p.error) { "The document could not be compiled." } else { "" };
        hint(ui, body, &t, text, None);
    } else {
        l.pages.show(ui, &t, body, false);
    }
    if let Some((f, n)) = open { a.open_at(Location::new(at.machine, f), n.map(|n| n.saturating_sub(1))); }
}

/// A centred message with an optional button; answers whether it was pressed.
pub fn hint(ui: &mut Ui, r: Rect, t: &Theme, text: &str, button: Option<&str>) -> Option<()> {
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
        let l = self.live.get(&tab).filter(|l| l.running.is_none() && l.compiled == Some(l.seen.0) && (l.pages.is_empty() && !l.pages.is_loading() || l.pages.is_drawn()))?;
        Some((l.pages.count(), l.problems.iter().map(|p| p.text.clone()).collect(), l.message.clone().map(|m| m.0)))
    }
    pub fn folder(&self, tab: u64) -> Option<String> { self.live.get(&tab)?.dir.clone() }
}
