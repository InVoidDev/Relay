//! Pages of a PDF document on screen: scrolling, zoom, text selection and
//! search. The LaTeX preview and the PDF viewer both show their pages with it.

use crate::icons::{self, Icon};
use crate::theme::Theme;
use egui::{Color32, Event, Key, Rect, RichText, Sense, TextEdit, Ui, UiBuilder, Vec2, pos2, vec2};
use relay_preview::pdf::{Letter, Pages, PdfEvent};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

const GAP: f32 = 12.0;
/// Limits in logical pixels per point.
const SCALES: std::ops::RangeInclusive<f32> = 0.05..=12.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Fit { Width, Page }

/// Sizes are relative to the fitted one, which is 100 %.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Zoom { Fit(Fit), Times(f32) }

struct Drawn { version: u64, scale: f32, image: egui::TextureHandle }
type Place = (usize, usize);

#[derive(Default)]
struct Search { query: String, focus: bool, hits: Vec<(usize, Range<usize>)>, at: usize, step: bool }

pub struct PageView {
    pages: Pages,
    /// The last version asked for, and the one shown.
    version: u64,
    shown: u64,
    sizes: Vec<(f32, f32)>,
    drawn: HashMap<usize, Drawn>,
    asked: (u64, Vec<(usize, f32)>),
    /// What 100 % means here.
    base: Fit,
    zoom: Zoom,
    /// Scale of the last frame, to notice that the panel changed its size.
    scale: f32,
    offset: Vec2,
    jump: Option<Vec2>,
    text: BTreeMap<usize, Vec<Letter>>,
    text_asked: HashSet<usize>,
    selected: Option<(Place, Place)>,
    search: Option<Search>,
    /// The page number being typed.
    page: Option<String>,
    /// Why the document cannot be shown, and whether a password may help.
    pub error: Option<(String, bool)>,
    loading: bool,
}

/// Where everything is in this frame.
pub struct Layout { scale: f32, fitted: f32, tops: Vec<f32>, widest: f32, body: Vec2, current: usize }

impl PageView {
    pub fn new(emit: impl Fn(PdfEvent) + Send + 'static, base: Fit) -> Self {
        Self {
            pages: Pages::new(crate::preview::place(&["pdf"]), emit), version: 0, shown: 0, sizes: vec![], drawn: HashMap::new(), asked: (0, vec![]), base, zoom: Zoom::Fit(base), scale: 0.0, offset: Vec2::ZERO, jump: None,
            text: BTreeMap::new(), text_asked: HashSet::new(), selected: None, search: None, page: None, error: None, loading: false,
        }
    }
    /// Shows another document, or a newer version of the same one, in place.
    pub fn load(&mut self, pdf: Arc<Vec<u8>>, password: &str) { self.version += 1; self.loading = true; self.pages.load(self.version, pdf, password); }
    pub fn unlock(&mut self, password: &str) { self.loading = true; self.pages.unlock(password); }
    pub fn is_empty(&self) -> bool { self.sizes.is_empty() }
    #[cfg(test)]
    pub fn count(&self) -> usize { self.sizes.len() }
    pub fn is_loading(&self) -> bool { self.loading }
    /// The place to come back to, and where it was.
    pub fn position(&self) -> Vec2 { if self.scale > 0.0 { self.offset / self.scale } else { self.jump.unwrap_or(Vec2::ZERO) } }
    pub fn go_to(&mut self, p: Vec2) { if self.scale > 0.0 { self.jump = Some(p * self.scale); } else { self.jump = Some(p); } }

    pub fn event(&mut self, ctx: &egui::Context, e: PdfEvent) {
        match e {
            PdfEvent::Loaded { version, pages } if version == self.version => {
                self.shown = version;
                (self.sizes, self.loading, self.error, self.asked.0) = (pages, false, None, 0);
                self.drawn.retain(|p, _| *p < self.sizes.len());
                (self.text, self.text_asked, self.selected) = Default::default();
                if let Some(s) = &mut self.search { s.hits.clear(); }
            }
            PdfEvent::Page { version, page, scale, width, height, rgba } if version == self.shown => {
                let img = egui::ColorImage::from_rgba_premultiplied([width as usize, height as usize], &rgba);
                self.drawn.insert(page, Drawn { version, scale, image: ctx.load_texture("page", img, Default::default()) });
            }
            PdfEvent::Text { version, page, letters } if version == self.shown => { self.text.insert(page, letters); self.find_on(page); }
            PdfEvent::Failed { version, error, locked } if version == self.version => (self.error, self.loading) = (Some((error, locked)), false),
            _ => {}
        }
    }

    pub fn layout(&self, body: Vec2) -> Layout {
        let widest = self.sizes.iter().map(|s| s.0).fold(1.0, f32::max);
        let tallest = self.sizes.iter().map(|s| s.1).fold(1.0, f32::max);
        let fit = |f| { let w = (body.x - 2.0 * GAP) / widest; let s = match f { Fit::Width => w, Fit::Page => w.min((body.y - 2.0 * GAP) / tallest) }; s.clamp(0.1, 6.0) };
        let fitted = fit(self.base);
        let scale = match self.zoom { Zoom::Fit(f) => fit(f), Zoom::Times(k) => (fitted * k).clamp(*SCALES.start(), *SCALES.end()) };
        let tops: Vec<f32> = self.sizes.iter().scan(GAP, |y, s| { let at = *y; *y += (s.1 * scale).round() + GAP; Some(at) }).collect();
        let current = tops.iter().rposition(|y| *y <= self.offset.y + body.y / 3.0).unwrap_or(0);
        Layout { scale, fitted, tops, widest, body, current }
    }
    pub fn percent(&self, l: &Layout) -> f32 { l.scale / l.fitted * 100.0 }

    fn go(&mut self, l: &Layout, page: usize) { if let Some(y) = l.tops.get(page.min(l.tops.len().saturating_sub(1))) { self.jump = Some(vec2(self.offset.x, y - GAP)); } }

    /// Changes the size while `anchor`, relative to the view, stays where it is.
    fn zoom_to(&mut self, l: &Layout, times: f32, anchor: Vec2) {
        let k = (times.clamp(0.1, 16.0) * l.fitted).clamp(*SCALES.start(), *SCALES.end()) / l.fitted;
        self.zoom = Zoom::Times(k);
        self.jump = Some((self.offset + anchor) * (k * l.fitted / l.scale) - anchor);
        self.scale = k * l.fitted;
    }
    pub fn zoom_by(&mut self, body: Vec2, k: f32) { let l = self.layout(body); self.zoom_to(&l, l.scale / l.fitted * k, body / 2.0); }
    pub fn zoom_reset(&mut self) { self.zoom = Zoom::Fit(self.base); }

    /// Navigation and zoom controls.
    pub fn bar(&mut self, ui: &mut Ui, t: &Theme, l: &Layout) {
        if self.sizes.is_empty() { return; }
        ui.spacing_mut().item_spacing.x = 3.0;
        let flat = |s: String| egui::Button::new(RichText::new(s).size(11.5).color(t.muted)).frame(false);
        if icons::button(ui, Icon::ChevronUp, t.muted, "Previous page").clicked() { self.go(l, l.current.saturating_sub(1)); }
        if icons::button(ui, Icon::ChevronDown, t.muted, "Next page").clicked() { self.go(l, l.current + 1); }
        if let Some(mut s) = self.page.take() {
            let e = ui.add(TextEdit::singleline(&mut s).desired_width(38.0).hint_text("Page"));
            if e.lost_focus() { if let (Ok(n), true) = (s.trim().parse::<usize>(), ui.input(|i| i.key_pressed(Key::Enter))) { self.go(l, n.saturating_sub(1)); } } else { e.request_focus(); self.page = Some(s); }
        } else if ui.add(flat(format!("{} / {}", l.current + 1, l.tops.len()))).on_hover_text("Go to a page").clicked() { self.page = Some(String::new()); }
        ui.add_space(8.0);
        let now = l.scale / l.fitted;
        if icons::button(ui, Icon::Minus, t.muted, "Smaller").clicked() { self.zoom_to(l, now / 1.2, l.body / 2.0); }
        if ui.add(flat(format!("{:.0} %", self.percent(l)))).on_hover_text("Reset to the fitted size").clicked() { self.zoom_reset(); }
        if icons::button(ui, Icon::Plus, t.muted, "Larger").clicked() { self.zoom_to(l, now * 1.2, l.body / 2.0); }
        for (f, icon, tip) in [(Fit::Page, Icon::Page, "Fit the page"), (Fit::Width, Icon::Width, "Fit the width")] {
            if icons::toggle(ui, icon, self.zoom == Zoom::Fit(f), t.muted, t.accent, tip).clicked() { self.zoom = Zoom::Fit(f); }
        }
        if self.search.is_some() { self.search_field(ui, t, l); }
    }

    fn search_field(&mut self, ui: &mut Ui, t: &Theme, l: &Layout) {
        let Some(mut s) = self.search.take() else { return };
        ui.add_space(8.0);
        let e = ui.add(TextEdit::singleline(&mut s.query).desired_width((ui.available_width() - 130.0).clamp(60.0, 180.0)).hint_text("Find"));
        if std::mem::take(&mut s.focus) { e.request_focus(); }
        let (enter, shift, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.modifiers.shift, i.key_pressed(Key::Escape)));
        if e.changed() {
            s.hits = self.text.iter().flat_map(|(p, x)| hits(x, &s.query).into_iter().map(move |r| (*p, r))).collect();
            // The search starts at the page being read.
            s.at = s.hits.iter().position(|h| h.0 >= l.current).unwrap_or(0);
            s.step = true;
        }
        let n = s.hits.len();
        let mut by = 0;
        if e.lost_focus() && enter { by = if shift { -1 } else { 1 }; e.request_focus(); }
        if icons::button(ui, Icon::ChevronUp, t.muted, "Previous match").clicked() { by = -1; }
        if icons::button(ui, Icon::ChevronDown, t.muted, "Next match").clicked() { by = 1; }
        if by != 0 && n > 0 { s.at = (s.at as i64 + by).rem_euclid(n as i64) as usize; s.step = true; }
        let searching = self.text.len() < self.sizes.len();
        let count = if s.query.is_empty() { String::new() } else if n > 0 { format!("{} of {n}{}", s.at + 1, if searching { "+" } else { "" }) } else if searching { "Searching…".into() } else { "Not found".into() };
        ui.label(RichText::new(count).size(11.5).color(t.muted));
        let close = icons::button(ui, Icon::Close, t.muted, "Close").clicked() || esc;
        if !close { self.search = Some(s); }
    }
    pub fn find(&mut self) { let s = self.search.get_or_insert_default(); s.focus = true; }
    pub fn find_step(&mut self, next: bool) {
        match &mut self.search { Some(s) if !s.hits.is_empty() => { let n = s.hits.len(); s.at = (s.at + if next { 1 } else { n - 1 }) % n; s.step = true; } _ => self.find() }
    }
    pub fn ask_page(&mut self) { self.page = Some(String::new()); }
    fn find_on(&mut self, page: usize) {
        let (Some(s), Some(x)) = (&mut self.search, self.text.get(&page)) else { return };
        let new = hits(x, &s.query);
        if new.is_empty() { return; }
        let at = s.hits.partition_point(|h| h.0 < page);
        let first = s.hits.is_empty();
        if !first && at <= s.at { s.at += new.len(); }
        s.hits.splice(at..at, new.into_iter().map(|r| (page, r)));
        if first { s.step = true; }
    }

    fn letter_at(&self, l: &Layout, page: usize, p: Vec2) -> Option<usize> {
        let x = self.text.get(&page)?;
        let p = p / l.scale;
        // The nearest character, with lines counting more than columns.
        let far = |b: &[f32; 4]| { let d = |v: f32, a: f32, b: f32| (a - v).max(v - b).max(0.0); d(p.y, b[1], b[3]) * 4.0 + d(p.x, b[0], b[2]) };
        let (i, b) = x.iter().enumerate().filter(|(_, c)| c.at[2] > c.at[0]).map(|(i, c)| (i, c.at)).min_by(|a, b| far(&a.1).total_cmp(&far(&b.1)))?;
        Some(i + usize::from(p.x > (b[0] + b[2]) / 2.0))
    }
    pub fn selection(&self) -> Option<String> {
        let (a, b) = self.selected?;
        let (a, b) = (a.min(b), a.max(b));
        let s: String = self.text.range(a.0..=b.0).map(|(p, x)| x[if *p == a.0 { a.1.min(x.len()) } else { 0 }..if *p == b.0 { b.1.min(x.len()) } else { x.len() }].iter().map(|l| l.c).collect::<String>()).collect::<Vec<_>>().join("\n");
        (!s.is_empty()).then_some(s)
    }

    pub fn show(&mut self, ui: &mut Ui, t: &Theme, body: Rect, focus: bool) {
        let ppp = ui.ctx().pixels_per_point();
        let l = self.layout(body.size());
        let scale = l.scale;
        // When the panel changes its size, the same text stays in view.
        if self.scale == 0.0 { if let Some(j) = &mut self.jump { *j *= scale; } }
        else if (self.scale - scale).abs() > 1e-4 && self.jump.is_none() { self.jump = Some(self.offset * (scale / self.scale)); }
        self.scale = scale;
        let size = vec2((l.widest * scale + 2.0 * GAP).max(body.width()), l.tops.last().zip(self.sizes.last()).map_or(0.0, |(y, s)| y + s.1 * scale + GAP));
        let sizes = self.sizes.clone();
        let place = |i: usize| {
            let (w, h) = ((sizes[i].0 * scale).round(), (sizes[i].1 * scale).round());
            Rect::from_min_size(pos2(((size.x - w) / 2.0).max(GAP), l.tops[i]), vec2(w, h))
        };
        let resp = ui.interact(body, ui.scope_id().with("pages"), Sense::click_and_drag());
        if focus || resp.clicked() || resp.drag_started() { resp.request_focus(); }
        resp.context_menu(|ui| if ui.add_enabled(self.selection().is_some(), egui::Button::new("Copy")).clicked() { if let Some(s) = self.selection() { ui.ctx().copy_text(s); } ui.close(); });
        if resp.has_focus() {
            ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, egui::EventFilter { vertical_arrows: true, horizontal_arrows: true, ..Default::default() }));
            let line = 60.0;
            let by = ui.input(|i| {
                let k = |k| i.num_presses(k) as f32;
                vec2(line * (k(Key::ArrowRight) - k(Key::ArrowLeft)), line * (k(Key::ArrowDown) - k(Key::ArrowUp)) + body.height() * 0.9 * (k(Key::PageDown) + k(Key::Space) - k(Key::PageUp)) + size.y * (k(Key::End) - k(Key::Home)))
            });
            if by != Vec2::ZERO { self.jump = Some(self.offset + by); }
            if ui.input(|i| i.events.iter().any(|e| matches!(e, Event::Copy))) && let Some(s) = self.selection() { ui.ctx().copy_text(s); }
        }
        if ui.rect_contains_pointer(body) {
            let (d, p) = ui.input(|i| (i.zoom_delta(), i.pointer.latest_pos()));
            if d != 1.0 { self.zoom_to(&l, scale / l.fitted * d, p.map_or(body.size() / 2.0, |p| p - body.min)); ui.ctx().request_repaint(); }
        }
        // Selecting text.
        let offset = self.offset;
        let under = |p: egui::Pos2| { let q = p - body.min + offset; (0..sizes.len()).min_by(|a, b| { let d = |i| { let r = place(i); (r.min.y - q.y).max(q.y - r.max.y).max(0.0) }; d(*a).total_cmp(&d(*b)) }).map(|i| (i, q - place(i).min.to_vec2())) };
        let over = resp.hover_pos().and_then(under).filter(|(i, q)| { let q = *q / scale; self.text.get(i).is_some_and(|x| x.iter().any(|c| c.at[0] - 2.0 <= q.x && q.x <= c.at[2] + 2.0 && c.at[1] <= q.y && q.y <= c.at[3])) });
        if over.is_some() { ui.ctx().set_cursor_icon(egui::CursorIcon::Text); }
        let find = |v: &Self, p: egui::Pos2| under(p).and_then(|(i, q)| Some((i, v.letter_at(&l, i, q)?)));
        if resp.drag_started_by(egui::PointerButton::Primary) { self.selected = ui.input(|i| i.pointer.press_origin()).and_then(|p| find(self, p)).map(|p| (p, p)); }
        if resp.dragged_by(egui::PointerButton::Primary) && let Some(p) = resp.interact_pointer_pos() {
            if let (Some(s), Some(q)) = (self.selected, find(self, p)) { self.selected = Some((s.0, q)); }
            // Beyond the edge the text comes along.
            let past = (p.y - body.max.y).max(0.0) + (p.y - body.min.y).min(0.0);
            if past != 0.0 { self.jump = Some(self.offset + vec2(0.0, past.clamp(-30.0, 30.0))); ui.ctx().request_repaint(); }
        } else if resp.double_clicked() && let Some((i, k)) = resp.interact_pointer_pos().and_then(|p| find(self, p)) {
            let x = &self.text[&i];
            let word = |k: usize| x.get(k).is_some_and(|l| l.c.is_alphanumeric() || l.c == '_');
            let k = if word(k) { k } else { k.saturating_sub(1) };
            let (mut a, mut b) = (k, k);
            while a > 0 && word(a - 1) { a -= 1; }
            while word(b) { b += 1; }
            self.selected = Some(((i, a), (i, b)));
        } else if resp.clicked() { self.selected = None; }

        // Bring a match into view.
        if let Some((p, r)) = self.search.as_mut().and_then(|s| std::mem::take(&mut s.step).then(|| s.hits.get(s.at).cloned()).flatten()) && let Some(c) = self.text.get(&p).and_then(|x| x.get(r.start)) {
            let at = place(p).min.to_vec2() + vec2(c.at[0], c.at[1]) * scale;
            let v = Rect::from_min_size(self.offset.to_pos2(), body.size()).shrink(40.0);
            if !v.contains(at.to_pos2()) { self.jump = Some(vec2(if at.x < v.min.x || at.x > v.max.x { at.x - body.width() / 2.0 } else { self.offset.x }, at.y - body.height() / 3.0)); }
        }

        let mut wanted: Vec<usize> = Vec::new();
        let marks = |i: usize, r: &Range<usize>| -> Vec<Rect> {
            // One rectangle per line rather than per character.
            let mut v: Vec<Rect> = Vec::new();
            for c in self.text.get(&i).and_then(|x| x.get(r.clone())).unwrap_or(&[]) {
                let b = Rect::from_min_max(pos2(c.at[0], c.at[1]) * scale, pos2(c.at[2], c.at[3]) * scale);
                match v.last_mut() { Some(l) if (l.min.y - b.min.y).abs() < 1.0 && b.min.x >= l.min.x => *l = l.union(b), _ => v.push(b) }
            }
            v
        };
        let mut offset = self.offset;
        let jump = self.jump.take();
        ui.scope_builder(UiBuilder::new().max_rect(body).id_salt("scroll"), |ui| {
            let mut s = egui::ScrollArea::both().auto_shrink(false).scroll_source(egui::scroll_area::ScrollSource { drag: egui::scroll_area::DragScroll::Never, ..Default::default() });
            if let Some(j) = jump { let max = (size - body.size()).max(Vec2::ZERO); s = s.scroll_offset(j.clamp(Vec2::ZERO, max)); }
            let out = s.show_viewport(ui, |ui, view| {
                ui.set_min_size(size);
                let origin = ui.min_rect().min;
                for i in 0..self.sizes.len() {
                    let r = place(i);
                    if r.min.y > view.max.y || r.max.y < view.min.y { continue; }
                    wanted.push(i);
                    // On whole pixels, so that text stays sharp.
                    let min = origin + r.min.to_vec2();
                    let r = Rect::from_min_size(pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp), r.size());
                    ui.painter().rect_filled(r, 0.0, Color32::WHITE);
                    // An older picture stands in until the new one is ready.
                    if let Some(d) = self.drawn.get(&i) { ui.painter().image(d.image.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE); }
                    ui.painter().rect_stroke(r, 0.0, egui::Stroke::new(1.0, t.border), egui::StrokeKind::Outside);
                    let mark = |b: Rect, c: Color32| { ui.painter().rect_filled(b.translate(r.min.to_vec2()), 1.0, c); };
                    if let Some(s) = &self.search { for (k, (_, h)) in s.hits.iter().enumerate().skip(s.hits.partition_point(|h| h.0 < i)).take_while(|h| h.1.0 == i) {
                        for b in marks(i, h) { mark(b, if k == s.at { Color32::from_rgba_unmultiplied(255, 140, 0, 130) } else { Color32::from_rgba_unmultiplied(255, 210, 0, 90) }); }
                    } }
                    if let Some((a, b)) = self.selected.map(|(a, b)| (a.min(b), a.max(b))) && a.0 <= i && i <= b.0 {
                        for b in marks(i, &(if a.0 == i { a.1 } else { 0 }..if b.0 == i { b.1 } else { self.text.get(&i).map_or(0, Vec::len) })) { mark(b, Color32::from_rgba_unmultiplied(60, 130, 240, 80)); }
                    }
                }
            });
            offset = out.state.clamped_offset();
        });
        self.offset = offset;
        let visible = wanted.clone();
        // Neighbours are prepared, so that scrolling does not show blank pages.
        if let (Some(a), Some(b)) = (wanted.first().copied(), wanted.last().copied()) {
            if b + 1 < self.sizes.len() { wanted.push(b + 1); }
            if a > 0 { wanted.push(a - 1); }
        }
        let near: HashSet<usize> = wanted.iter().copied().collect();
        self.drawn.retain(|p, _| near.contains(p));
        let scale = scale * ppp;
        let missing: Vec<(usize, f32)> = wanted.iter().copied().filter(|p| self.drawn.get(p).is_none_or(|d| d.version != self.shown || d.scale != scale)).map(|p| (p, scale)).collect();
        if self.asked.0 != self.shown || !missing.iter().all(|m| self.asked.1.contains(m)) { self.pages.want(missing.clone()); self.asked = (self.shown, missing); }
        // Text of what is on screen, or of everything while searching.
        let all = self.search.as_ref().is_some_and(|s| !s.query.is_empty());
        let text: Vec<usize> = visible.iter().copied().chain(if all { 0..self.sizes.len() } else { 0..0 }).filter(|p| !self.text_asked.contains(p)).collect();
        if !text.is_empty() {
            self.text_asked.extend(&text);
            let mut open: Vec<usize> = self.text_asked.iter().copied().filter(|p| !self.text.contains_key(p)).collect();
            // From the page being read to the end, and then from the start.
            open.sort_unstable_by_key(|p| (*p < l.current, *p));
            self.pages.text(open);
        }
    }
}

/// Places where `query` occurs, ignoring case; line ends count as blanks.
fn hits(x: &[Letter], query: &str) -> Vec<Range<usize>> {
    let fold = |c: char| if c.is_whitespace() { ' ' } else { c.to_lowercase().next().unwrap_or(c) };
    let q: Vec<char> = query.chars().map(fold).collect();
    if q.is_empty() || x.len() < q.len() { return vec![]; }
    let (mut v, mut i) = (Vec::new(), 0);
    while i + q.len() <= x.len() {
        if (0..q.len()).all(|k| fold(x[i + k].c) == q[k]) { v.push(i..i + q.len()); i += q.len(); } else { i += 1; }
    }
    v
}

#[cfg(test)]
impl PageView {
    /// All visible pages are drawn from the newest version.
    pub fn is_drawn(&self) -> bool { !self.loading && !self.drawn.is_empty() && self.shown == self.version && self.drawn.values().all(|d| d.version == self.shown) }
    pub fn found(&self) -> usize { self.search.as_ref().map_or(0, |s| s.hits.len()) }
    pub fn search_for(&mut self, q: &str) { self.find(); self.search.as_mut().unwrap().query = q.into(); for p in self.text.keys().copied().collect::<Vec<_>>() { self.find_on(p); } }
    pub fn select_page(&mut self, p: usize) { self.selected = Some(((p, 0), (p, usize::MAX))); }
    pub fn drawn_scale(&self) -> f32 { self.scale }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(base: Fit) -> PageView { PageView { sizes: vec![(600.0, 800.0), (600.0, 800.0), (800.0, 600.0)], ..PageView::new(|_| {}, base) } }

    #[test]
    fn the_fitted_size_is_one_hundred_percent() {
        for (base, body, fitted) in [(Fit::Width, vec2(424.0, 900.0), 0.5), (Fit::Page, vec2(824.0, 424.0), 0.5), (Fit::Page, vec2(424.0, 2000.0), 0.5)] {
            let mut v = view(base);
            let l = v.layout(body);
            assert_eq!((l.scale, v.percent(&l)), (fitted, 100.0));
            // One and a half times that is 150 %.
            v.zoom_by(body, 1.5);
            let l = v.layout(body);
            assert_eq!((l.scale, v.percent(&l).round()), (fitted * 1.5, 150.0));
            // The relation survives another panel size.
            let l = v.layout(body * 2.0);
            assert_eq!(v.percent(&l).round(), 150.0);
            v.zoom_reset();
            let l = v.layout(body);
            assert_eq!((l.scale, v.percent(&l)), (fitted, 100.0));
        }
        // Fitting the width of pages that are fitted as a whole is a larger size.
        let mut v = view(Fit::Page);
        v.zoom = Zoom::Fit(Fit::Width);
        let l = v.layout(vec2(824.0, 424.0));
        assert_eq!((l.scale, v.percent(&l)), (1.0, 200.0));
    }

    #[test]
    fn zooming_keeps_the_point_under_the_pointer() {
        let mut v = view(Fit::Width);
        let body = vec2(424.0, 400.0);
        v.offset = vec2(0.0, 500.0);
        let (l, anchor) = (v.layout(body), vec2(100.0, 200.0));
        v.zoom_to(&l, 2.0, anchor);
        assert_eq!(v.jump.unwrap() + anchor, vec2(200.0, 1400.0));
    }

    #[test]
    fn matches_span_lines_and_ignore_case() {
        let x: Vec<Letter> = "The big\nBIG ending".chars().map(|c| Letter { c, at: [0.0; 4] }).collect();
        assert_eq!(hits(&x, "big"), [4..7, 8..11]);
        assert_eq!(hits(&x, "big big").first(), Some(&(4..11)));
        assert!(hits(&x, "").is_empty() && hits(&x, "nothing").is_empty());
    }
}
