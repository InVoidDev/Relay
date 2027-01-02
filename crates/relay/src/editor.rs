//! The text editing widget. Only visible lines are ever laid out.

use crate::theme::Theme;
use egui::text::{CCursor, LayoutJob, TextFormat};
use egui::{Align2, Color32, Event, EventFilter, FontId, Galley, Id, ImeEvent, Key, Modifiers, PointerButton, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, pos2, vec2};
use relay_core::buffer::{Buffer, Change, Group, Motion, Sel, char_width};
use relay_core::git::{GutterHunk, LineMark};
use relay_core::highlight::LineSpans;
use relay_core::complete;
use relay_core::settings::{Snippet, expand_snippet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

pub const MINIMAP: f32 = 92.0;
const LONG_LINE: usize = 1500;

#[derive(Clone, Copy, PartialEq)]
enum Unit { Char, Word, Line }

#[derive(Clone)]
enum Drag {
    Select { unit: Unit, origin: Range<usize> },
    Column { line: usize, x: f32 },
    Minimap { grab: f32 },
}

pub struct Complete { items: Vec<Item>, sel: usize, start: usize }
#[derive(Clone)]
struct Item { label: String, snippet: Option<String>, note: &'static str }
impl Item {
    fn word(s: &str) -> Self { Self { label: s.to_owned(), snippet: None, note: "" } }
    /// Something known of C. Where its arguments are there already, only the name.
    fn known(k: &complete::Known, name_only: bool) -> Self { Self { label: k.name.into(), snippet: k.body.clone().filter(|_| !name_only), note: k.note } }
}

/// Per-tab presentation state of a buffer.
#[derive(Default)]
pub struct View {
    /// Horizontal in points, vertical in rows.
    pub scroll: Vec2,
    /// Header and last hidden line of each fold; sorted and disjoint.
    pub folds: Vec<(usize, usize)>,
    drag: Option<Drag>,
    /// Scroll so that the main caret is visible; `true` centres it.
    pub reveal: Option<bool>,
    pub want_focus: bool,
    minimap: Option<(u64, egui::TextureHandle)>,
    preedit: String,
    last_input: f64,
    text_width: f32,
    pub complete: Option<Complete>,
    /// Remaining snippet stops.
    stops: Vec<Range<usize>>,
    /// Changes already accounted for when the stops were computed.
    stops_skip: usize,
    /// The last stop is the end of what was inserted, so that being there is being done.
    stops_end: bool,
    /// Rows that fit, from the last frame.
    pub rows: f32,
}

pub struct Options<'a> {
    pub theme: &'a Theme,
    pub font: FontId,
    pub line_height: f32,
    pub line_numbers: bool,
    pub minimap: bool,
    pub highlight_line: bool,
    pub whitespace: bool,
    pub pair: bool,
    pub autocomplete: bool,
    pub read_only: bool,
    pub snippets: &'a [Snippet],
    pub syntax: &'a str,
    /// Headers beside the document.
    pub headers: &'a [String],
}

/// Annotations computed outside of the widget.
#[derive(Default)]
pub struct Decor<'a> {
    pub spans: &'a [LineSpans],
    pub spans_gen: u64,
    pub hunks: &'a [GutterHunk],
    pub find: &'a [Range<usize>],
    pub line_bg: Option<&'a dyn Fn(usize) -> Option<Color32>>,
}

pub struct Output {
    pub response: Response,
    /// A changed region whose gutter mark was clicked.
    pub hunk: Option<(usize, Pos2)>,
}

impl View {
    fn hidden_before(&self, line: usize) -> usize {
        self.folds.iter().take_while(|f| f.0 < line).map(|f| f.1.min(line - 1) - f.0).sum()
    }
    pub fn row_of(&self, line: usize) -> usize { line - self.hidden_before(line) }
    pub fn line_at(&self, row: usize) -> usize {
        let mut line = row;
        for f in &self.folds {
            if line <= f.0 { break; }
            line += f.1 - f.0;
        }
        line
    }
    pub fn row_count(&self, b: &Buffer) -> usize { b.lines() - self.folds.iter().map(|f| f.1 - f.0).sum::<usize>() }

    /// Vertical movement that skips folded lines.
    fn step(&self, rows: usize, line: usize, d: isize) -> usize {
        let r = (self.row_of(line) as isize + d).clamp(0, rows as isize - 1) as usize;
        self.line_at(r)
    }

    /// Keeps folds and snippet stops aligned with an edit.
    pub fn on_change(&mut self, c: &Change) {
        let last = c.line + c.old_lines - 1;
        let d = c.new_lines as isize - c.old_lines as isize;
        self.folds.retain_mut(|f| {
            if c.line > f.1 || (c.line == f.0 && last == f.0 && d == 0) { return true; }
            if last < f.0 || (last == f.0 && c.line < f.0) || (last <= f.0 && c.line <= f.0 && d >= 0 && c.range.is_empty() && c.line < f.0) {
                f.0 = f.0.wrapping_add_signed(d);
                f.1 = f.1.wrapping_add_signed(d);
                return true;
            }
            false
        });
        if self.stops_skip > 0 { self.stops_skip -= 1; return; }
        let delta = c.inserted as isize - c.range.len() as isize;
        for (i, s) in self.stops.iter_mut().enumerate() {
            if s.start > c.range.start || (s.start == c.range.start && i > 0) { *s = s.start.wrapping_add_signed(delta)..s.end.wrapping_add_signed(delta); }
            else if s.end >= c.range.end { s.end = s.end.wrapping_add_signed(delta); }
        }
    }

    pub fn toggle_fold(&mut self, b: &Buffer, line: usize) {
        if let Some(i) = self.folds.iter().position(|f| f.0 == line) { self.folds.remove(i); return; }
        if let Some(end) = fold_end(b, line) {
            self.folds.retain(|f| f.1 <= line || f.0 > end);
            self.folds.push((line, end));
            self.folds.sort_unstable();
        }
    }
    /// Folds the innermost region around `line`, or opens the one there.
    pub fn toggle_fold_around(&mut self, b: &mut Buffer) {
        let line = b.line_of(b.main().head);
        let head = if self.folds.iter().any(|f| f.0 == line) || fold_end(b, line).is_some() { Some(line) } else {
            (0..line).rev().take(5000).find(|l| fold_end(b, *l).is_some_and(|e| e >= line))
        };
        if let Some(h) = head { self.toggle_fold(b, h); b.set_sels(vec![Sel::caret(b.line_end(h))]); }
    }
    pub fn fold_all(&mut self, b: &Buffer) {
        self.folds.clear();
        let mut l = 0;
        while l < b.lines() {
            match fold_end(b, l) { Some(e) => { self.folds.push((l, e)); l = e + 1; } None => l += 1 }
        }
    }
    fn unfold_carets(&mut self, b: &Buffer) {
        if self.folds.is_empty() { return; }
        for s in b.sels() {
            let l = b.line_of(s.head);
            self.folds.retain(|f| !(f.0 < l && l <= f.1));
        }
    }
}

/// Last line of the more-indented block below `line`.
fn fold_end(b: &Buffer, line: usize) -> Option<usize> {
    let blank = |l: usize| b.line_slice(l).chars().all(char::is_whitespace);
    let width = |l: usize| { let n = b.leading_ws(l); b.column(b.line_start(l) + n) };
    if line + 1 >= b.lines() || blank(line) { return None; }
    let base = width(line);
    let mut end = None;
    for l in line + 1..b.lines() {
        if blank(l) { continue; }
        if width(l) <= base { break; }
        end = Some(l);
    }
    end
}

struct Line {
    galley: Arc<Galley>,
    x0: f32,
    first: usize,
    count: usize,
    /// Display index of each character when tabs were expanded.
    map: Option<Vec<usize>>,
    cw: f32,
}

impl Line {
    fn x(&self, i: usize) -> f32 {
        if i < self.first { return self.x0 - (self.first - i) as f32 * self.cw; }
        let n = i - self.first;
        let k = self.map.as_ref().map_or(n.min(self.count), |m| m[n.min(self.count)]);
        self.x0 + self.galley.pos_from_cursor(CCursor::new(k)).min.x + n.saturating_sub(self.count) as f32 * self.cw
    }
    fn index(&self, x: f32) -> usize {
        let k = usize::from(self.galley.cursor_from_pos(vec2(x - self.x0, 1.0)).index);
        self.first + match &self.map {
            Some(m) => m.iter().position(|d| *d >= k).unwrap_or(self.count).min(self.count),
            None => k.min(self.count),
        }
    }
}

fn layout_line(ui: &Ui, b: &Buffer, line: usize, spans: Option<&LineSpans>, o: &Options, cw: f32, window: Range<f32>) -> Line {
    let s = b.line_slice(line);
    let n = s.len_chars();
    let (first, count) = if n > LONG_LINE {
        let f = ((window.start / cw) as usize).saturating_sub(8).min(n);
        (f, (((window.end - window.start) / cw) as usize + 16).min(n - f))
    } else { (0, n) };
    let text = s.slice(first..first + count).to_string();
    let fmt = |c| TextFormat { font_id: o.font.clone(), color: c, line_height: Some(o.line_height), ..Default::default() };
    let mut job = LayoutJob { break_on_newline: false, ..Default::default() };
    job.wrap.max_width = f32::INFINITY;
    let styles = &o.theme.syntax;
    let mut map = None;
    let plain = [relay_core::highlight::Span { len: u32::MAX, style: 0 }];
    let spans: &[_] = match spans { Some(s) if !s.is_empty() && first == 0 && count == n => s, _ => &plain };
    if text.contains('\t') {
        let (mut m, mut col, mut at) = (Vec::with_capacity(count + 1), 0, 0);
        let mut pieces = spans.iter();
        let (mut left, mut style) = (0u32, 0u8);
        let mut run = String::new();
        for c in text.chars() {
            while left == 0 {
                if !run.is_empty() { job.append(&run, 0.0, fmt(styles[style as usize])); run.clear(); }
                match pieces.next() { Some(p) => (left, style) = (p.len, p.style), None => (left, style) = (u32::MAX, 0) }
            }
            left = left.saturating_sub(c.len_utf8() as u32);
            m.push(at);
            let w = char_width(c, col, b.indent.width);
            if c == '\t' { run.extend(std::iter::repeat_n(' ', w)); at += w; } else { run.push(c); at += 1; }
            col += w;
        }
        m.push(at);
        if !run.is_empty() { job.append(&run, 0.0, fmt(styles[style as usize])); }
        map = Some(m);
    } else {
        let mut at = 0usize;
        for sp in spans {
            // Spans may lag behind an edit; never split a character.
            let mut end = at.saturating_add(sp.len as usize).min(text.len());
            while !text.is_char_boundary(end) { end += 1; }
            if end > at { job.append(&text[at..end], 0.0, fmt(styles[sp.style as usize])); }
            at = end;
        }
        if at < text.len() { job.append(&text[at..], 0.0, fmt(styles[0])); }
    }
    if job.sections.is_empty() { job.append("", 0.0, fmt(styles[0])); }
    Line { galley: ui.painter().layout_job(job), x0: first as f32 * cw, first, count, map, cw }
}

pub fn show(ui: &mut Ui, id: Id, b: &mut Buffer, v: &mut View, d: &Decor, o: &Options) -> Output {
    let full = ui.available_rect_before_wrap();
    let response = ui.interact(full, id, Sense::click_and_drag());
    ui.advance_cursor_after_rect(full);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Editor"));
    let t = o.theme;
    let cw = ui.painter().fonts_mut(|f| f.glyph_width(&o.font, 'm'));
    let lh = o.line_height;
    let now = ui.input(|i| i.time);
    let p = ui.painter().with_clip_rect(full);
    p.rect_filled(full, 0.0, t.editor);

    let digits = b.lines().to_string().len().max(3);
    let gutter = if o.line_numbers { digits as f32 * cw + 30.0 } else { 20.0 };
    let mm = if o.minimap && full.width() > 420.0 { MINIMAP } else { 0.0 };
    let area = Rect::from_min_max(full.min + vec2(gutter, 0.0), full.max - vec2(mm, 0.0));
    let mm_rect = Rect::from_min_max(pos2(area.max.x, full.min.y), full.max);
    v.rows = area.height() / lh;
    let top_pad = 4.0;

    if v.want_focus { v.want_focus = false; response.request_focus(); }
    let keys = ui.memory(|m| m.has_focus(id));
    let focused = keys && ui.input(|i| i.focused);
    if keys {
        // The filter only sticks from the second focused frame on.
        if response.gained_focus() { ui.ctx().request_repaint(); }
        ui.memory_mut(|m| m.set_focus_lock_filter(id, EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
    }
    let before = (b.version, b.main());
    if keys { keyboard(ui, b, v, o, now); }

    // ---- scrolling ------------------------------------------------------
    if response.contains_pointer() {
        let s = ui.input(|i| i.smooth_scroll_delta);
        if s != Vec2::ZERO { v.scroll -= vec2(s.x, s.y / lh); v.complete = None; }
    }
    if (b.version, b.main()) != before { v.reveal.get_or_insert(false); v.last_input = now; }
    for c in ui.input(|i| i.pointer.any_pressed()).then_some(()).iter() { let _ = c; v.last_input = now; }
    let span_of = |l: usize| d.spans.get(l);
    let win = |v: &View| v.scroll.x..v.scroll.x + area.width();
    if let Some(center) = v.reveal.take() {
        v.unfold_carets(b);
        let h = b.main().head;
        let line = b.line_of(h);
        let row = v.row_of(line) as f32;
        let margin = if v.rows > 8.0 { 2.0 } else { 0.0 };
        if center && (row < v.scroll.y + margin || row > v.scroll.y + v.rows - margin - 1.0) {
            v.scroll.y = row - v.rows / 2.0;
        } else {
            v.scroll.y = v.scroll.y.min(row - margin).max(row + 1.5 + margin - v.rows);
        }
        let l = layout_line(ui, b, line, span_of(line), o, cw, win(v));
        let x = l.x(h - b.line_start(line));
        v.text_width = v.text_width.max(x + cw);
        v.scroll.x = v.scroll.x.min((x - 4.0 * cw).max(0.0)).max(x + 6.0 * cw - area.width());
    }
    let rows = v.row_count(b);
    v.scroll.y = v.scroll.y.clamp(0.0, (rows - 1) as f32);
    v.scroll.x = v.scroll.x.clamp(0.0, (v.text_width + 8.0 * cw - area.width()).max(0.0));

    let origin = area.min + vec2(6.0 - v.scroll.x, top_pad);
    let row_y = |v: &View, r: usize| origin.y + (r as f32 - v.scroll.y) * lh;
    let first_row = v.scroll.y as usize;
    let last_row = ((v.scroll.y + v.rows).ceil() as usize + 1).min(rows);
    let lines: Vec<(usize, usize, Line)> = (first_row..last_row).map(|r| {
        let l = v.line_at(r);
        (r, l, layout_line(ui, b, l, span_of(l), o, cw, win(v)))
    }).collect();
    let widest = lines.iter().map(|l| l.2.x(l.2.first + l.2.count).max(b.line_slice(l.1).len_chars() as f32 * cw * f32::from(u8::from(l.2.count > LONG_LINE)))).fold(0.0, f32::max);
    v.text_width = widest.max(v.scroll.x + area.width() - 8.0 * cw);

    // ---- mouse ----------------------------------------------------------
    let hit = |pos: Pos2, v: &View| -> usize {
        let r = (((pos.y - origin.y) / lh + v.scroll.y).max(0.0) as usize).min(rows - 1);
        let l = v.line_at(r);
        let made;
        let ln = match lines.iter().find(|x| x.1 == l) { Some(x) => &x.2, None => { made = layout_line(ui, b, l, span_of(l), o, cw, win(v)); &made } };
        b.line_start(l) + ln.index(pos.x - origin.x)
    };
    let mut hunk = None;
    let pointer = response.interact_pointer_pos().or(ui.input(|i| i.pointer.latest_pos())).unwrap_or(full.min);
    let mods = ui.input(|i| i.modifiers);
    let visible_mm = mm > 0.0;
    let mm_rows = full.height() / 2.0;
    let mm_top = if rows as f32 <= mm_rows { 0.0 } else { v.scroll.y / (rows - 1) as f32 * (rows as f32 - mm_rows + 0.0).max(0.0) };
    let pressed = response.is_pointer_button_down_on() && ui.input(|i| i.pointer.any_pressed());
    let mut new_sels: Option<Vec<Sel>> = None;
    if pressed && !ui.input(|i| i.pointer.button_pressed(PointerButton::Secondary)) {
        response.request_focus();
        v.complete = None;
        v.stops.clear();
        if visible_mm && mm_rect.contains(pointer) {
            let row = (pointer.y - full.min.y) / 2.0 + mm_top;
            let inside = row >= v.scroll.y && row <= v.scroll.y + v.rows;
            v.drag = Some(Drag::Minimap { grab: if inside { row - v.scroll.y } else { v.rows / 2.0 } });
        } else if pointer.x < area.min.x - 14.0 && pointer.x < full.min.x + 10.0 && !d.hunks.is_empty() && {
            let l = b.line_of(hit(pos2(area.min.x, pointer.y), v));
            hunk = d.hunks.iter().position(|h| h.lines.contains(&l) || (h.lines.is_empty() && h.lines.start == l)).map(|i| (i, pointer));
            hunk.is_some()
        } {
        } else if pointer.x < area.min.x && pointer.x > area.min.x - 16.0 {
            let l = b.line_of(hit(pos2(area.min.x, pointer.y), v));
            v.toggle_fold(b, l);
        } else {
            let at = hit(pointer, v);
            let clicks = click_count(ui, id, pointer, now);
            if ui.input(|i| i.pointer.button_pressed(PointerButton::Middle)) || (mods.alt && !mods.command) {
                v.drag = Some(Drag::Column { line: b.line_of(at), x: pointer.x - origin.x });
                new_sels = Some(vec![Sel::caret(at)]);
            } else {
                let unit = if pointer.x < area.min.x || clicks >= 3 { Unit::Line } else if clicks == 2 { Unit::Word } else { Unit::Char };
                let r = expand(b, at, unit);
                let mut s = if mods.command { b.sels().to_vec() } else { vec![] };
                if mods.shift && !mods.command {
                    let a = b.main().anchor;
                    s = vec![Sel::new(a, at)];
                    v.drag = Some(Drag::Select { unit, origin: a..a });
                } else {
                    s.push(Sel::new(r.start, r.end));
                    v.drag = Some(Drag::Select { unit, origin: r });
                }
                new_sels = Some(s);
            }
        }
    } else if response.dragged() || (response.is_pointer_button_down_on() && matches!(v.drag, Some(Drag::Minimap { .. }))) {
        if !matches!(v.drag, Some(Drag::Minimap { .. })) && !area.y_range().contains(pointer.y) {
            // Keep scrolling while the pointer is held outside.
            let over = if pointer.y < area.min.y { pointer.y - area.min.y } else { pointer.y - area.max.y };
            v.scroll.y = (v.scroll.y + over / lh * 0.25).clamp(0.0, (rows - 1) as f32);
            ui.ctx().request_repaint();
        }
        match v.drag.clone() {
            Some(Drag::Minimap { grab }) => {
                // Invert the relation between scroll position and offset.
                let y = (pointer.y - full.min.y) / 2.0 - grab;
                let k = if rows as f32 <= mm_rows { 0.0 } else { (rows as f32 - mm_rows) / (rows - 1) as f32 };
                v.scroll.y = (y / (1.0 - k).max(1e-4)).clamp(0.0, (rows - 1) as f32);
                ui.ctx().request_repaint();
            }
            Some(Drag::Select { unit, origin: r0 }) => {
                let r = expand(b, hit(pointer, v), unit);
                let s = if r.start < r0.start { Sel::new(r0.end, r.start) } else { Sel::new(r0.start, r.end.max(r0.end)) };
                let mut all = if mods.command { b.sels().to_vec() } else { vec![] };
                if mods.command { all.pop(); }
                all.push(s);
                if all != b.sels() { new_sels = Some(all); }
            }
            Some(Drag::Column { line, x }) => {
                let to = b.line_of(hit(pointer, v));
                let (a, z) = (line.min(to), line.max(to));
                let s: Vec<Sel> = (a..=z).filter_map(|l| {
                    let ln = layout_line(ui, b, l, None, o, cw, win(v));
                    let ls = b.line_start(l);
                    let (i, j) = (ln.index(x), ln.index(pointer.x - origin.x));
                    (z == a || i != j || ln.count > 0).then(|| Sel::new(ls + i, ls + j))
                }).collect();
                if !s.is_empty() { new_sels = Some(s); }
            }
            None => {}
        }
    }
    if ui.input(|i| !i.pointer.any_down()) { v.drag = None; }
    if let Some(s) = new_sels { b.set_sels(s); v.last_input = now; ui.ctx().request_repaint(); }
    if response.hovered() {
        let over_text = area.contains(pointer);
        ui.ctx().set_cursor_icon(if over_text { egui::CursorIcon::Text } else { egui::CursorIcon::Default });
    }

    // ---- painting -------------------------------------------------------
    let text_p = p.with_clip_rect(area);
    let main_line = b.line_of(b.main().head);
    for (r, l, _) in &lines {
        let y = row_y(v, *r);
        let band = Rect::from_min_max(pos2(area.min.x, y), pos2(area.max.x, y + lh));
        if let Some(c) = d.line_bg.and_then(|f| f(*l)) { text_p.rect_filled(band, 0.0, c); }
        else if o.highlight_line && focused && *l == main_line && b.main().is_empty() { text_p.rect_filled(band, 0.0, t.line); }
    }
    let shown = lines.first().map_or(0, |l| l.1)..lines.last().map_or(0, |l| l.1 + 1);
    let chars = b.line_start(shown.start)..b.line_end(shown.end.saturating_sub(1));
    let fill = |range: Range<usize>, color: Color32, newline: bool| {
        if range.end < chars.start || range.start > chars.end { return; }
        let (a, z) = (b.line_of(range.start), b.line_of(range.end));
        for (r, l, ln) in lines.iter().filter(|x| x.1 >= a && x.1 <= z) {
            let ls = b.line_start(*l);
            let x1 = if *l == a { ln.x(range.start - ls) } else { 0.0 };
            let x2 = if *l == z { ln.x(range.end - ls) } else { ln.x(b.line_end(*l) - ls) + if newline { cw * 0.6 } else { 0.0 } };
            if x2 > x1 {
                let y = row_y(v, *r);
                text_p.rect_filled(Rect::from_min_max(pos2(origin.x + x1, y), pos2(origin.x + x2, y + lh)), 2.0, color);
            }
        }
    };
    let from = d.find.partition_point(|r| r.end < chars.start);
    for r in d.find[from..].iter().take_while(|r| r.start <= chars.end) { fill(r.clone(), t.find, false); }
    for s in b.sels().iter().filter(|s| !s.is_empty()) { fill(s.range(), t.selection, true); }
    if focused && let Some((x, y)) = b.bracket_pair() {
        for q in [x, y] {
            let l = b.line_of(q);
            if let Some((r, _, ln)) = lines.iter().find(|x| x.1 == l) {
                let i = q - b.line_start(l);
                let base = row_y(v, *r) + lh - 2.0;
                text_p.hline(origin.x + ln.x(i)..=origin.x + ln.x(i + 1), base, Stroke::new(1.5, t.accent));
            }
        }
    }
    for (r, l, ln) in &lines {
        let y = row_y(v, *r);
        text_p.galley(pos2(origin.x + ln.x0, y), ln.galley.clone(), t.text);
        if o.whitespace {
            for (i, c) in b.line_slice(*l).chars().enumerate().skip(ln.first).take(ln.count).filter(|c| c.1 == ' ' || c.1 == '\t') {
                let (x1, x2) = (origin.x + ln.x(i), origin.x + ln.x(i + 1));
                if c == ' ' { text_p.circle_filled(pos2((x1 + x2) / 2.0, y + lh / 2.0), 0.9, t.faint); }
                else { text_p.hline(x1 + 2.0..=x2 - 2.0, y + lh / 2.0, Stroke::new(1.0, t.faint)); }
            }
        }
        let folded = v.folds.iter().any(|f| f.0 == *l);
        if folded {
            let x = origin.x + ln.x(ln.first + ln.count) + cw * 0.5;
            let tag = Rect::from_min_size(pos2(x, y + lh * 0.2), vec2(cw * 2.6, lh * 0.6));
            text_p.rect_filled(tag, 3.0, t.selected);
            text_p.text(tag.center() - vec2(0.0, 1.0), Align2::CENTER_CENTER, "···", o.font.clone(), t.muted);
        }
        if o.line_numbers {
            let c = if b.sels().iter().any(|s| b.line_of(s.head) == *l) { t.text } else { t.faint };
            p.text(pos2(area.min.x - 18.0, y + lh / 2.0), Align2::RIGHT_CENTER, l + 1, FontId::new(o.font.size * 0.92, o.font.family.clone()), c);
        }
        let hovering_gutter = response.hovered() && pointer.x < area.min.x;
        if folded || (hovering_gutter && fold_end(b, *l).is_some()) {
            let r = Rect::from_center_size(pos2(area.min.x - 8.0, y + lh / 2.0), vec2(9.0, 9.0));
            crate::icons::paint(&p, r, if folded { crate::icons::Icon::ChevronRight } else { crate::icons::Icon::ChevronDown }, t.muted);
        }
    }
    for h in d.hunks {
        let (a, z) = (h.lines.start, h.lines.end);
        if z < shown.start || a > shown.end { continue; }
        for (r, l, _) in &lines {
            let y = row_y(v, *r);
            let bar = |y0: f32, y1: f32, c| p.rect_filled(Rect::from_min_max(pos2(full.min.x + 2.0, y0), pos2(full.min.x + 5.0, y1)), 1.0, c);
            match h.mark() {
                LineMark::DeletedAbove if *l == a => { p.add(egui::Shape::convex_polygon(vec![pos2(full.min.x + 2.0, y - 4.0), pos2(full.min.x + 8.0, y), pos2(full.min.x + 2.0, y + 4.0)], t.deleted, Stroke::NONE)); }
                LineMark::Added if h.lines.contains(l) => { bar(y, y + lh, t.added); }
                LineMark::Modified if h.lines.contains(l) => { bar(y, y + lh, t.modified); }
                _ => {}
            }
        }
    }

    // ---- carets ---------------------------------------------------------
    let blink = ((now - v.last_input) % 1.06) < 0.53;
    let mut caret = None;
    for (i, s) in b.sels().iter().enumerate() {
        let l = b.line_of(s.head);
        let Some((r, _, ln)) = lines.iter().find(|x| x.1 == l) else { continue };
        let at = pos2(origin.x + ln.x(s.head - b.line_start(l)), row_y(v, *r));
        let rect = Rect::from_min_size(at + vec2(-0.75, 1.0), vec2(1.8, lh - 2.0));
        if i + 1 == b.sels().len() { caret = Some(rect); }
        if focused && (blink || v.drag.is_some()) && !o.read_only { text_p.rect_filled(rect, 0.0, t.caret); }
    }
    if focused {
        let wait = 0.53 - (now - v.last_input).rem_euclid(0.53);
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait + 0.005));
        if let Some(c) = caret {
            if !v.preedit.is_empty() {
                let g = text_p.layout_no_wrap(v.preedit.clone(), o.font.clone(), t.text);
                let r = Rect::from_min_size(c.min, g.size());
                text_p.rect_filled(r, 0.0, t.raised);
                text_p.galley(r.min, g, t.text);
                text_p.hline(r.x_range(), r.max.y, Stroke::new(1.0, t.accent));
            }
            ui.output_mut(|out| out.ime = Some(egui::output::IMEOutput {
                purpose: egui::IMEPurpose::Normal, rect: area, cursor_rect: c, should_interrupt_composition: false,
            }));
            completion_popup(ui, v, o, c, area);
        }
    }

    if visible_mm { minimap(ui, &p, mm_rect, b, v, d, o, mm_top, rows); }
    else if rows as f32 > v.rows {
        let h = (full.height() * v.rows / rows as f32).max(24.0);
        let y = full.min.y + (full.height() - h) * v.scroll.y / (rows - 1).max(1) as f32;
        p.rect_filled(Rect::from_min_size(pos2(full.max.x - 6.0, y), vec2(4.0, h)), 2.0, t.faint.gamma_multiply(0.6));
    }
    Output { response, hunk }
}

fn expand(b: &Buffer, p: usize, u: Unit) -> Range<usize> {
    match u {
        Unit::Char => p..p,
        Unit::Word => b.word_at(p),
        Unit::Line => { let l = b.line_of(p); b.line_start(l)..b.line_start(l + 1).min(b.len()) }
    }
}

/// egui reports double clicks on release; selection must react on press.
fn click_count(ui: &Ui, id: Id, pos: Pos2, now: f64) -> u32 {
    ui.data_mut(|d| {
        let s = d.get_temp_mut_or(id.with("clicks"), (0.0f64, Pos2::ZERO, 0u32));
        s.2 = if now - s.0 < 0.4 && s.1.distance(pos) < 5.0 { s.2 % 3 + 1 } else { 1 };
        (s.0, s.1) = (now, pos);
        s.2
    })
}

fn keyboard(ui: &Ui, b: &mut Buffer, v: &mut View, o: &Options, now: f64) {
    let events = ui.input(|i| i.events.clone());
    for e in events {
        let version = b.version;
        let mut typed = false;
        match e {
            Event::Text(s) if !o.read_only => {
                for c in s.chars().filter(|c| !c.is_control()) { b.type_char(c, o.pair); }
                typed = s.chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_');
                // Names of headers have more than letters in them.
                typed |= complete::is_c(o.syntax) && complete::include(&before_caret(b)).is_some();
                if !typed { v.complete = None; }
            }
            Event::Paste(s) if !o.read_only => b.paste(&s),
            Event::MiddleClickPaste { .. } => {}
            Event::Copy => ui.ctx().copy_text(b.copy()),
            Event::Cut if !o.read_only => {
                ui.ctx().copy_text(b.copy());
                if b.sels().iter().all(Sel::is_empty) { b.delete_lines(); } else { b.insert("", Group::Single); }
            }
            Event::Ime(ImeEvent::Preedit { text, .. }) => v.preedit = text,
            Event::Ime(ImeEvent::Commit(s)) if !o.read_only => { v.preedit.clear(); b.insert(&s, Group::Typing); }
            Event::Key { key, pressed: true, modifiers: m, .. } => {
                if v.complete.is_some() && !o.read_only && popup_key(b, v, o, key, m) { v.last_input = now; continue; }
                key_press(b, v, o, key, m);
                typed = key == Key::Backspace && v.complete.is_some();
            }
            _ => {}
        }
        if typed && o.autocomplete && b.version != version { suggest(b, v, o, false); }
        v.last_input = now;
    }
}

fn key_press(b: &mut Buffer, v: &mut View, o: &Options, key: Key, m: Modifiers) {
    let word = if cfg!(target_os = "macos") { m.alt } else { m.ctrl };
    let line = cfg!(target_os = "macos") && m.mac_cmd;
    let page = (v.rows - 2.0).max(1.0) as isize;
    // Other combinations belong to commands.
    if m.alt && !word { return; }
    let motion = match key {
        Key::ArrowLeft if line => Motion::LineStart,
        Key::ArrowRight if line => Motion::LineEnd,
        Key::ArrowLeft => if word { Motion::WordLeft } else { Motion::Left },
        Key::ArrowRight => if word { Motion::WordRight } else { Motion::Right },
        Key::ArrowUp if line => Motion::DocStart,
        Key::ArrowDown if line => Motion::DocEnd,
        Key::ArrowUp | Key::ArrowDown if m.command => { v.scroll.y += if key == Key::ArrowUp { -1.0 } else { 1.0 }; return; }
        Key::ArrowUp => { v.stops.clear(); Motion::Up }
        Key::ArrowDown => { v.stops.clear(); Motion::Down }
        Key::Home => if m.command { Motion::DocStart } else { Motion::LineStart },
        Key::End => if m.command { Motion::DocEnd } else { Motion::LineEnd },
        Key::PageUp if !m.command => { v.scroll.y -= page as f32; Motion::Lines(-page) }
        Key::PageDown if !m.command => { v.scroll.y += page as f32; Motion::Lines(page) }
        Key::Escape => {
            if !v.stops.is_empty() { v.stops.clear(); }
            else if b.sels().len() > 1 { let s = b.main(); b.set_sels(vec![s]); }
            else { let s = Sel::caret(b.main().head); b.set_sels(vec![s]); }
            return;
        }
        _ if o.read_only => return,
        Key::Backspace => return b.delete(if line { Motion::LineStart } else if word { Motion::WordLeft } else { Motion::Left }),
        Key::Delete => return b.delete(if line { Motion::LineEnd } else if word { Motion::WordRight } else { Motion::Right }),
        Key::Enter if m.command => {
            let l = b.line_of(b.main().head);
            let e = if m.shift { b.line_start(l) } else { b.line_end(l) };
            b.set_sels(vec![Sel::caret(e)]);
            b.newline();
            if m.shift { let e = b.line_end(l); b.set_sels(vec![Sel::caret(e)]); }
            return;
        }
        Key::Enter => { v.stops.clear(); return b.newline(); }
        Key::Tab if m.ctrl || m.command => return,
        Key::Tab if m.shift => return b.unindent_lines(),
        Key::Tab => {
            if v.stops_end && let [end] = &v.stops[..] && b.main().head >= end.end { v.stops.clear(); }
            if !v.stops.is_empty() {
                let s = v.stops.remove(0);
                b.set_sels(vec![Sel::new(s.start, s.end)]);
                return;
            }
            // A trigger word directly before the caret expands.
            let h = b.main().head;
            if b.sels().len() == 1 && b.main().is_empty() {
                let r = b.word_at(h);
                let w = b.slice(r.start..h);
                if r.end == h && let Some(s) = o.snippets.iter().find(|s| s.trigger == w && (s.syntax.is_empty() || s.syntax == o.syntax)) {
                    return insert_snippet(b, v, r.start, &s.body);
                }
            }
            return b.tab();
        }
        _ => return,
    };
    v.complete = None;
    let rows = v.row_count(b);
    b.move_sels(motion, m.shift, |l, d| v.step(rows, l, d));
}

fn insert_snippet(b: &mut Buffer, v: &mut View, start: usize, body: &str) {
    let h = b.main().head;
    let l = b.line_of(start);
    let ws: String = b.line_text(l).chars().take(b.leading_ws(l)).collect();
    let (text, stops) = expand_snippet(body, &ws, &b.indent.unit());
    b.set_sels(vec![Sel::new(start, h)]);
    b.insert(&text, Group::Single);
    let mut s: Vec<Range<usize>> = stops.iter().map(|r| r.start + start..r.end + start).collect();
    let first = s.remove(0);
    b.set_sels(vec![Sel::new(first.start, first.end)]);
    v.stops_end = s.last().is_some_and(|s| s.end == start + text.chars().count());
    v.stops = s;
    v.stops_skip = b.pending_changes();
}

fn before_caret(b: &Buffer) -> String { let h = b.main().head; b.slice(b.line_start(b.line_of(h))..h) }

/// What can follow `#` in C: a directive, or the name of a header. `None` if
/// the caret is not at such a place.
fn suggest_directive(b: &Buffer, o: &Options, forced: bool) -> Option<Option<Complete>> {
    let (h, line) = (b.main().head, before_caret(b));
    let at = |from: usize| (h - line.chars().count() + from, line.chars().skip(from).collect::<String>().to_lowercase());
    let (items, start): (Vec<Item>, usize) = if let Some((from, own)) = complete::include(&line) {
        let (start, name) = at(from);
        let end = if own { '"' } else { '>' };
        let closed = b.char_at(h) == Some(end);
        let all: Vec<&str> = if own { o.headers.iter().map(String::as_str).collect() } else { complete::HEADERS.to_vec() };
        (all.into_iter().filter(|x| x.to_lowercase().starts_with(&name) && !(closed && x.len() == name.len())).map(|x| Item { label: x.into(), snippet: (!closed).then(|| format!("{}{end}", x.replace('$', "\\$"))), note: "" }).collect(), start)
    } else {
        let (start, name) = at(complete::directive(&line)?);
        if !forced && (name.is_empty() || complete::DIRECTIVES.contains(&name.as_str())) { return Some(None); }
        (complete::DIRECTIVES.iter().filter(|d| d.starts_with(&name)).map(|d| Item { snippet: (!matches!(*d, "else" | "endif")).then(|| format!("{d} ")), ..Item::word(d) }).collect(), start)
    };
    Some((!items.is_empty()).then_some(Complete { items, sel: 0, start }))
}

/// Proposes words from the surrounding text, plus snippets, and for C what is
/// known of the language.
pub fn suggest(b: &Buffer, v: &mut View, o: &Options, forced: bool) {
    v.complete = None;
    let h = b.main().head;
    if b.sels().len() != 1 || !b.main().is_empty() { return; }
    let c = complete::is_c(o.syntax);
    if c && let Some(x) = suggest_directive(b, o, forced) { v.complete = x; return; }
    let start = b.word_at(h).start.min(h);
    let prefix = b.slice(start..h);
    if (prefix.chars().count() < 2 && !forced) || prefix.starts_with(|c: char| c.is_ascii_digit()) { return; }
    let line = b.line_of(h);
    let range = b.line_start(line.saturating_sub(4000))..b.line_start((line + 4000).min(b.lines()));
    let text = b.slice(range.clone());
    let here = start - range.start;
    let lower = prefix.to_lowercase();
    // Not in comments and strings, nor for members of a structure.
    let member = start > 0 && match b.char_at(start - 1) { Some('.') => true, Some('>') => start > 1 && b.char_at(start - 2) == Some('-'), _ => false };
    let c = c && !member && complete::in_code(&b.slice(range.start..h));
    // Enter after a finished word is a new line, not the next longer word.
    if c && !forced && complete::known(&prefix).is_some_and(|k| k.body.is_none()) { return; }
    // Distance to the caret ranks candidates that match equally well.
    let mut found: std::collections::HashMap<&str, usize> = Default::default();
    let mut word: Option<(usize, usize)> = None;
    for (chars, (i, c)) in text.char_indices().chain([(text.len(), ' ')]).enumerate() {
        if c.is_alphanumeric() || c == '_' { word.get_or_insert((i, chars)); }
        else if let Some((a, at)) = word.take() {
            let w = &text[a..i];
            if at != here && w.len() > prefix.len() && w.len() < 80 && w.to_lowercase().starts_with(&lower) {
                let d = at.abs_diff(here);
                found.entry(w).and_modify(|x| *x = d.min(*x)).or_insert(d);
            }
        }
    }
    let mut words: Vec<(bool, usize, &str)> = found.into_iter().map(|(w, d)| (!w.starts_with(&prefix), d, w)).collect();
    words.sort_unstable();
    let snippets = o.snippets.iter().filter(|s| (s.syntax.is_empty() || s.syntax == o.syntax) && s.trigger.starts_with(&prefix))
        .map(|s| Item { label: s.trigger.clone(), snippet: Some(s.body.clone()), note: "snippet" });
    let mut items: Vec<Item> = snippets.collect();
    if c {
        let called = b.char_at(h) == Some('(');
        // A whole function is only offered where one can begin.
        let main = !words.iter().any(|w| w.2 == "main") && b.slice(b.line_start(line)..start).trim().is_empty();
        let usable = |k: &complete::Known| k.name != "main" || main;
        let all: Vec<&str> = words.iter().map(|w| w.2).collect();
        items.extend(all.iter().map(|w| complete::known(w).filter(|k| usable(k)).map_or_else(|| Item::word(w), |k| Item::known(k, called))));
        let rest = |exact: bool| complete::KNOWN.iter().filter(|k| usable(k) && !all.contains(&k.name)).filter(|k| if exact { k.name.starts_with(&prefix) } else { !k.name.starts_with(&prefix) && k.name.to_lowercase().starts_with(&lower) }).map(|k| Item::known(k, called)).collect::<Vec<_>>();
        items.extend(rest(true));
        items.extend(rest(false));
        let mut seen = std::collections::HashSet::new();
        items.sort_by_key(|i| i.label != prefix && i.note != "snippet");
        items.retain(|i| (i.label != prefix || i.snippet.is_some()) && seen.insert(i.label.clone()));
    } else { items.extend(words.into_iter().map(|w| Item::word(w.2))); }
    items.truncate(40);
    if !items.is_empty() { v.complete = Some(Complete { items, sel: 0, start }); }
}

fn popup_key(b: &mut Buffer, v: &mut View, _o: &Options, key: Key, m: Modifiers) -> bool {
    let Some(c) = &mut v.complete else { return false };
    if m.any() { return false; }
    let n = c.items.len();
    match key {
        Key::ArrowDown => c.sel = (c.sel + 1) % n,
        Key::ArrowUp => c.sel = (c.sel + n - 1) % n,
        Key::Escape => v.complete = None,
        Key::Tab | Key::Enter => { let i = c.sel; accept(b, v, i); }
        _ => return false,
    }
    true
}

fn accept(b: &mut Buffer, v: &mut View, i: usize) {
    let Some(c) = v.complete.take() else { return };
    let Some(item) = c.items.get(i) else { return };
    match &item.snippet {
        Some(body) => insert_snippet(b, v, c.start, body),
        None => { let h = b.main().head; b.set_sels(vec![Sel::new(c.start, h)]); b.insert(&item.label, Group::Single); }
    }
}

fn completion_popup(ui: &Ui, v: &mut View, o: &Options, caret: Rect, area: Rect) {
    let Some(c) = &mut v.complete else { return };
    let t = o.theme;
    let (rh, shown) = (o.line_height, c.items.len().min(8));
    let w = 260.0;
    let below = caret.max.y + 2.0 + shown as f32 * rh < area.max.y;
    let min = pos2(caret.min.x.min(area.max.x - w).max(area.min.x), if below { caret.max.y + 2.0 } else { caret.min.y - 6.0 - shown as f32 * rh });
    let r = Rect::from_min_size(min, vec2(w, shown as f32 * rh + 4.0));
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::unique("complete")));
    p.rect(r, 4.0, t.raised, Stroke::new(1.0, t.border), egui::StrokeKind::Outside);
    let top = c.sel.saturating_sub(shown - 1);
    for (k, item) in c.items.iter().enumerate().skip(top).take(shown) {
        let row = Rect::from_min_size(r.min + vec2(2.0, 2.0 + (k - top) as f32 * rh), vec2(w - 4.0, rh));
        if k == c.sel { p.rect_filled(row, 3.0, t.selection); }
        p.with_clip_rect(row).text(row.left_center() + vec2(6.0, 0.0), Align2::LEFT_CENTER, &item.label, o.font.clone(), t.text);
        if !item.note.is_empty() { p.text(row.right_center() - vec2(6.0, 0.0), Align2::RIGHT_CENTER, item.note, FontId::proportional(10.0), t.muted); }
    }
}

#[allow(clippy::too_many_arguments)]
fn minimap(ui: &Ui, p: &egui::Painter, r: Rect, b: &Buffer, v: &mut View, d: &Decor, o: &Options, top: f32, rows: usize) {
    const W: usize = 90;
    let t = o.theme;
    let first = top as usize;
    let n = ((r.height() / 2.0).ceil() as usize + 1).min(rows - first.min(rows));
    if n == 0 { return; }
    let mut h = std::hash::DefaultHasher::new();
    (b.version, d.spans_gen, first, n, &t.name, &v.folds).hash(&mut h);
    let key = h.finish();
    if v.minimap.as_ref().is_none_or(|m| m.0 != key) {
        let mut pixels = vec![Color32::TRANSPARENT; W * n * 2];
        for i in 0..n {
            let l = v.line_at(first + i);
            let empty = [];
            let spans: &[_] = d.spans.get(l).map_or(&empty, |s| s);
            let mut s = spans.iter();
            let (mut left, mut style, mut col) = (0u32, 0u8, 0usize);
            for c in b.line_slice(l).chars().take(W) {
                while left == 0 { match s.next() { Some(x) => (left, style) = (x.len, x.style), None => (left, style) = (u32::MAX, 0) } }
                left = left.saturating_sub(c.len_utf8() as u32);
                let w = char_width(c, col, b.indent.width);
                if !c.is_whitespace() {
                    let color = t.syntax[style as usize];
                    for x in col..(col + w).min(W) {
                        pixels[i * 2 * W + x] = color.gamma_multiply(0.62);
                        pixels[(i * 2 + 1) * W + x] = color.gamma_multiply(0.3);
                    }
                }
                col += w;
                if col >= W { break; }
            }
        }
        let img = egui::ColorImage::new([W, n * 2], pixels);
        match &mut v.minimap {
            Some(m) => { m.0 = key; m.1.set(img, egui::TextureOptions::NEAREST); }
            None => v.minimap = Some((key, ui.ctx().load_texture("minimap", img, egui::TextureOptions::NEAREST))),
        }
    }
    let p = p.with_clip_rect(r);
    let view = Rect::from_min_size(pos2(r.min.x, r.min.y + (v.scroll.y - top) * 2.0), vec2(r.width(), v.rows * 2.0));
    p.rect_filled(view, 0.0, t.text.gamma_multiply(if ui.rect_contains_pointer(r) { 0.09 } else { 0.05 }));
    let tex = &v.minimap.as_ref().unwrap().1;
    let at = pos2(r.min.x + 2.0, r.min.y - (top - first as f32) * 2.0);
    p.image(tex.id(), Rect::from_min_size(at, vec2(W as f32, n as f32 * 2.0)), Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;
    const SRC: &str = "fn a() {\n    x\n\n    y\n}\nfn b() {\n    z\n}\n";

    #[test]
    fn folding_maps_rows_and_lines() {
        let b = Buffer::new(SRC);
        let mut v = View::default();
        v.fold_all(&b);
        assert_eq!(v.folds, [(0, 3), (5, 6)]);
        assert_eq!(v.row_count(&b), b.lines() - 4);
        let lines: Vec<usize> = (0..v.row_count(&b)).map(|r| v.line_at(r)).collect();
        assert_eq!(lines, [0, 4, 5, 7, 8]);
        for (r, l) in lines.iter().enumerate() { assert_eq!(v.row_of(*l), r); }
        assert_eq!(v.step(v.row_count(&b), 0, 1), 4);
    }

    #[test]
    fn folds_follow_edits() {
        let mut b = Buffer::new(SRC);
        let mut v = View::default();
        v.toggle_fold(&b, 5);
        b.set_sels(vec![Sel::caret(0)]);
        b.insert("// one\n// two\n", Group::Single);
        for c in b.take_changes() { v.on_change(&c); }
        assert_eq!(v.folds, [(7, 8)]);
        b.set_sels(vec![Sel::caret(b.line_start(8) + 4)]);
        b.insert("q\n", Group::Single);
        for c in b.take_changes() { v.on_change(&c); }
        assert!(v.folds.is_empty(), "editing inside a fold opens it");
    }
}
