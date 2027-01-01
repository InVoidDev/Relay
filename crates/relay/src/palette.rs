//! Quick Open, the command palette and other pick lists.

use crate::app::App;
use crate::keys::Cmd;
use egui::{Align2, FontId, Key, Rect, Sense, vec2};
use relay_core::{Location, search};
use std::sync::{Arc, LazyLock};

pub struct Entry { pub label: String, pub detail: String, run: Option<Box<dyn FnOnce(&mut App) + Send>> }
impl Entry {
    pub fn new(label: &str, detail: &str, f: impl FnOnce(&mut App) + Send + 'static) -> Self {
        Self { label: label.into(), detail: detail.into(), run: Some(Box::new(f)) }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode { Files, Commands, Line, Symbols, List, Themes }

pub struct Palette {
    pub mode: Mode,
    hint: String,
    query: String,
    sel: usize,
    entries: Vec<Entry>,
    files: Vec<(Location, String, String)>,
    labels: Vec<String>,
    shown: Vec<usize>,
    built: bool,
    /// The list changed under an unchanged query.
    rebuilt: bool,
    /// Query for which `shown` was computed.
    filtered: Option<String>,
    index_gen: usize,
    /// Entry selected at first.
    start: usize,
    /// How far the results are scrolled.
    pub offset: f32,
}

impl Palette {
    pub fn new(mode: Mode) -> Self {
        let hint = match mode { Mode::Files => "Open file by name", Mode::Commands => "Run a command", Mode::Line => "Line number", Mode::Symbols => "Go to symbol", Mode::List => "", Mode::Themes => "Choose a theme; the arrow keys try them" };
        Self { mode, hint: hint.into(), query: String::new(), sel: 0, entries: vec![], files: vec![], labels: vec![], shown: vec![], built: false, rebuilt: false, filtered: None, index_gen: 0, start: 0, offset: 0.0 }
    }
    /// Themes, shown while they are being selected.
    pub fn themes(entries: Vec<Entry>, current: usize) -> Self {
        Self { labels: entries.iter().map(|e| e.label.clone()).collect(), entries, built: true, start: current, ..Self::new(Mode::Themes) }
    }
    pub fn list(hint: &str, entries: Vec<Entry>) -> Self {
        Self { hint: hint.into(), labels: entries.iter().map(|e| e.label.clone()).collect(), entries, built: true, ..Self::new(Mode::List) }
    }
}

#[cfg(test)]
impl Palette { pub fn count(&self) -> usize { self.shown.len() } pub fn query(&self) -> &str { &self.query } }

/// Refreshes the file lists of all reachable roots.
pub fn index(a: &mut App) {
    for r in a.ws.roots().collect::<Vec<_>>() {
        if !a.engine.state(&r.machine).online() { continue; }
        let (m, ex) = (a.engine.machine(&r.machine), a.settings.exclude.clone());
        a.task(async move { let f = search::list_files(&*m, &r.path, &ex, 100_000).await; (r, f) }, |a, (r, f)| if let Ok(f) = f { a.index.insert(r, Arc::new(f)); });
    }
}

fn build(a: &App, p: &mut Palette) {
    match p.mode {
        Mode::Files => {
            p.files.clear();
            let mut seen = std::collections::HashSet::new();
            for l in a.recent().iter().filter(|l| a.ws.root_of(l).is_some()).chain(a.docs.values().filter_map(|d| d.d.location.as_ref())) {
                if seen.insert(l.clone()) { p.files.push((l.clone(), rel(a, l), a.engine.title(&l.machine))); }
            }
            for r in a.ws.roots() {
                let Some(f) = a.index.get(&r) else { continue };
                let title = a.engine.title(&r.machine);
                for path in f.iter() {
                    let l = Location::new(r.machine.clone(), path.clone());
                    if seen.contains(&l) { continue; }
                    let s = relay_core::path::relative(path, &r.path);
                    p.files.push((l, relay_core::path::join(relay_core::path::name(&r.path), s), title.clone()));
                }
            }
            p.labels = p.files.iter().map(|f| f.1.clone()).collect();
        }
        Mode::Commands => {
            p.entries = Cmd::ALL.iter().map(|&c| Entry::new(c.title(), &a.keymap.label(c), move |a: &mut App| crate::commands::run(a, c))).collect();
            p.labels = p.entries.iter().map(|e| e.label.clone()).collect();
        }
        Mode::Symbols => {
            static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
                r"^\s*(?:(?:pub(?:\([a-z]+\))?|export|default|async|static|public|private|protected|abstract|final|unsafe|const|extern)\s+)*(?:(fn|struct|enum|trait|impl|mod|macro_rules!|class|interface|def|function|func|type|module|namespace)\s+(.+?)\s*(?:[{(:;=].*)?|(\#{1,6})\s+(.+)|\[+([^\]]+)\]+)$").unwrap());
            let Some(d) = a.doc() else { return };
            p.entries = d.d.buffer.text().lines().enumerate().filter_map(|(i, l)| {
                let c = RE.captures(l)?;
                let (kind, name) = match (c.get(1), c.get(3)) { (Some(k), _) => (k.as_str(), &c[2]), (_, Some(k)) => (k.as_str(), &c[4]), _ => ("section", &c[5]) };
                Some(Entry::new(name, &format!("{kind}  :{}", i + 1), move |a: &mut App| a.goto_line(i)))
            }).collect();
            p.labels = p.entries.iter().map(|e| e.label.clone()).collect();
        }
        Mode::Line | Mode::List | Mode::Themes => {}
    }
    p.rebuilt = p.built;
    p.built = true;
}

fn rel(a: &App, l: &Location) -> String {
    a.ws.root_of(l).map_or_else(|| l.path.clone(), |r| relay_core::path::join(relay_core::path::name(&r.path), relay_core::path::relative(&l.path, &r.path)))
}

pub fn show(a: &mut App) {
    let Some(mut p) = a.palette.take() else { return };
    let generation: usize = a.index.values().map(|v| Arc::as_ptr(v) as usize).fold(a.index.len(), usize::wrapping_add);
    // A menu left open would lie on top.
    if !p.built { egui::Popup::close_all(&a.ctx); }
    if !p.built || (p.mode == Mode::Files && generation != p.index_gen) { p.index_gen = generation; build(a, &mut p); }
    let t = a.theme.clone();
    let ctx = a.ctx.clone();
    let screen = ctx.content_rect();
    let w = 580f32.min(screen.width() - 40.0);
    let (down, up, enter, esc) = ctx.input_mut(|i| {
        let mut k = |k| i.consume_key(egui::Modifiers::NONE, k);
        (k(Key::ArrowDown), k(Key::ArrowUp), k(Key::Enter), k(Key::Escape))
    });
    let mut close = esc;
    let drop = (1.0 - crate::motion::appear(&ctx, egui::Id::unique("palette opens"))) * 10.0;
    let mut pick = None;
    let r = egui::Area::new(egui::Id::unique("palette")).order(egui::Order::Foreground).fixed_pos(egui::pos2(screen.center().x - w / 2.0, screen.min.y + 34.0 - drop)).show(&ctx, |ui| {
        egui::Frame::new().fill(t.raised).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(6.0).inner_margin(6.0).shadow(ui.visuals().popup_shadow).show(ui, |ui| {
            ui.set_width(w);
            let e = ui.add(egui::TextEdit::singleline(&mut p.query).hint_text(p.hint.clone()).desired_width(w - 8.0).font(FontId::proportional(14.0)));
            e.request_focus();
            // Sublime's shorthand: `>` commands, `:` line, `@` symbol.
            if p.mode == Mode::Files {
                let m = match p.query.chars().next() { Some(':') => Some(Mode::Line), Some('@') => Some(Mode::Symbols), Some('>') => Some(Mode::Commands), _ => None };
                if let Some(m) = m { p = Palette { query: p.query[1..].into(), ..Palette::new(m) }; build(a, &mut p); }
            }
            if p.mode == Mode::Line { return; }
            let typed = p.filtered.as_ref() != Some(&p.query);
            if typed || std::mem::take(&mut p.rebuilt) {
                p.shown = search::fuzzy(&p.query, &p.labels, 200, p.mode == Mode::Files);
                // The current theme stays selected until something is typed.
                p.sel = if !typed { p.sel.min(p.shown.len().saturating_sub(1)) } else if p.filtered.is_none() && p.query.is_empty() { p.start } else { 0 };
                p.filtered = Some(p.query.clone());
            }
            let n = p.shown.len();
            if down && n > 0 { p.sel = (p.sel + 1) % n; }
            if up && n > 0 { p.sel = (p.sel + n - 1) % n; }
            let rh = match p.mode { Mode::Files => 36.0, Mode::Themes => 46.0, _ => 23.0 };
            let max = if p.mode == Mode::Files { 10 } else { 15 };
            if n == 0 { ui.label(egui::RichText::new(if p.mode == Mode::Files && a.ws.roots().next().is_none() { "Add a folder to the workspace first" } else { "No matches" }).color(t.muted)); }
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut sa = egui::ScrollArea::vertical().max_height(rh * max as f32)
                // Not the height of whatever list was open before.
                .min_scrolled_height(rh * n.min(max) as f32).auto_shrink([false, true]);
            // The area remembers its position from the last time any list was open.
            if down || up || typed { sa = sa.vertical_scroll_offset((p.sel as f32 - max as f32 / 2.0).max(0.0) * rh); }
            let out = sa.show_rows(ui, rh, n, |ui, rows| for i in rows {
                let k = p.shown[i];
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), rh), Sense::click());
                if i == p.sel { ui.painter().rect_filled(rect, 3.0, t.selection); } else { crate::motion::glow(ui.ctx(), ui.painter(), rect, 3.0, t.hover, resp.id, resp.hovered()); }
                let pt = ui.painter().with_clip_rect(rect);
                let l = rect.shrink2(vec2(8.0, 3.0));
                if p.mode == Mode::Files {
                    let (loc, path, machine) = &p.files[k];
                    pt.text(l.left_top(), Align2::LEFT_TOP, loc.name(), FontId::proportional(13.0), t.text);
                    pt.text(l.left_bottom(), Align2::LEFT_BOTTOM, path, FontId::proportional(10.5), t.muted);
                    let g = pt.layout_no_wrap(machine.clone(), FontId::proportional(11.0), t.accent);
                    let at = egui::pos2(l.max.x - g.size().x, l.center().y - g.size().y / 2.0);
                    let icon = if loc.machine.is_local() { crate::icons::Icon::Laptop } else { crate::icons::Icon::Server };
                    crate::icons::paint(&pt, Rect::from_center_size(egui::pos2(at.x - 11.0, l.center().y), vec2(12.0, 12.0)), icon, t.accent);
                    pt.galley(at, g, t.accent);
                } else {
                    pt.text(l.left_center(), Align2::LEFT_CENTER, &p.entries[k].label, FontId::proportional(13.0), t.text);
                    pt.text(l.right_center(), Align2::RIGHT_CENTER, &p.entries[k].detail, FontId::proportional(11.0), t.muted);
                    if let Some(x) = a.themes.get(k).filter(|_| p.mode == Mode::Themes) { x.sample(&pt, Rect::from_min_max(egui::pos2(l.max.x - 74.0, l.min.y), l.max)); }
                }
                if resp.clicked() { pick = Some(i); }
            });
            p.offset = out.state.clamped_offset().y;
        })
    }).response;
    if p.mode == Mode::Themes && let Some(x) = p.shown.get(p.sel).map(|k| p.labels[*k].clone()) && x != a.theme.name { a.show_theme(Some(&x)); ctx.request_repaint(); }
    if ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|q| !r.rect.contains(q))) { close = true; }
    if p.mode == Mode::Line {
        if let Ok(n) = p.query.trim().parse::<usize>() && enter { a.goto_line(n.saturating_sub(1)); }
        close |= enter;
    } else if let Some(i) = pick.or(enter.then_some(p.sel)) {
        if let Some(&k) = p.shown.get(i) {
            crate::commands::focus_editor(a);
            if p.mode == Mode::Files { a.open(p.files[k].0.clone()); } else if let Some(f) = p.entries[k].run.take() { f(a); }
        }
        return;
    }
    if close { if p.mode == Mode::Themes { a.show_theme(None); } crate::commands::focus_editor(a); } else if a.palette.is_none() { a.palette = Some(p); }
}
