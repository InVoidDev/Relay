//! Three-way merge editor and two-way diffs.

use crate::app::{App, DocId};
use crate::editor::{self, Decor, View};
use crate::theme::Theme;
use egui::{Color32, Rect, RichText, Ui, UiBuilder, pos2, vec2};
use relay_core::buffer::{Buffer, Edit, Sel};
use relay_core::merge::{Choice, Chunk, ChunkKind, Hunk, MergeSession, diff, lines};
use std::ops::Range;

pub struct MergeUi {
    session: MergeSession,
    pub result: Buffer,
    local: Buffer,
    remote: Buffer,
    /// Local, remote, result.
    views: [View; 3],
    cur: usize,
}

fn count(s: &str) -> usize { lines(s).len() }

impl MergeUi {
    pub fn new(base: &str, local: &str, remote: &str, _syntax: &str) -> Self {
        let (session, text) = MergeSession::new(base, local, remote);
        let first = session.chunks.iter().position(|c| c.kind == ChunkKind::Conflict).or(session.chunks.iter().position(|c| c.kind != ChunkKind::Same)).unwrap_or(0);
        let mut m = Self { session, result: Buffer::new(&text), local: Buffer::new(local), remote: Buffer::new(remote), views: Default::default(), cur: first };
        m.reveal();
        m
    }
    pub fn is_for(&self, local: &str, remote: &str) -> bool { self.local.text() == local && self.remote.text() == remote }
    fn changes(&self) -> Vec<usize> { self.session.chunks.iter().enumerate().filter(|c| c.1.kind != ChunkKind::Same).map(|c| c.0).collect() }

    fn reveal(&mut self) {
        let Some(c) = self.session.chunks.get(self.cur) else { return };
        for (b, v, l) in [(&mut self.local, 0, c.starts[1]), (&mut self.remote, 1, c.starts[2])] {
            let l = l.min(b.lines() - 1);
            b.set_sels(vec![Sel::caret(b.line_start(l))]);
            self.views[v].reveal = Some(true);
        }
        let at = self.session.ranges[self.cur].start.min(self.result.len());
        self.result.set_sels(vec![Sel::caret(at)]);
        self.views[2].reveal = Some(true);
    }

    fn sync(&mut self) {
        for c in self.result.take_changes() { self.session.edited(c.range.clone(), c.inserted); self.views[2].on_change(&c); }
    }

    fn choose(&mut self, i: usize, choice: Choice) {
        self.sync();
        if let Some(e) = self.session.choose(i, choice) {
            self.result.edit_keeping_sels(vec![Edit { range: e.range, text: e.text }]);
            // `choose` has already moved the chunk ranges.
            for c in self.result.take_changes() { self.views[2].on_change(&c); }
        }
    }

    /// Chunk containing a line of the local (1) or remote (2) text.
    fn chunk_at(&self, side: usize, line: usize) -> Option<usize> {
        self.session.chunks.iter().enumerate().rev().find(|(_, c)| line >= c.starts[side]).map(|c| c.0)
    }
}

fn tint(c: Color32, t: &Theme) -> Color32 { t.editor.lerp_to_gamma(c, if t.dark { 0.24 } else { 0.26 }) }

fn chunk_color(c: &Chunk, side: usize, t: &Theme) -> Option<Color32> {
    Some(match c.kind {
        ChunkKind::Same => return None,
        ChunkKind::Conflict => tint(t.deleted, t),
        ChunkKind::Local if side == 2 => return None,
        ChunkKind::Remote if side == 1 => return None,
        _ => tint(if c.base.is_empty() { t.added } else { t.modified }, t),
    })
}

fn title(ui: &mut Ui, r: Rect, s: &str, t: &Theme) -> Rect {
    let h = Rect::from_min_size(r.min, vec2(r.width(), 20.0));
    ui.painter().rect_filled(h, 0.0, t.chrome);
    ui.painter().text(h.left_center() + vec2(10.0, 0.0), egui::Align2::LEFT_CENTER, s, egui::FontId::proportional(11.5), t.muted);
    Rect::from_min_max(pos2(r.min.x, h.max.y), r.max)
}

pub fn show(a: &mut App, ui: &mut Ui, id: DocId) {
    let Some(mut m) = a.docs.get_mut(&id).and_then(|d| d.merge.take()) else { return };
    let (t, s) = (a.theme.clone(), a.settings.clone());
    let d = &a.docs[&id].d;
    let machine = d.location.as_ref().map(|l| a.engine.title(&l.machine)).unwrap_or_default();
    let syntax = d.syntax.clone();
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let bar = 58.0;
    let top_h = ((full.height() - bar) * 0.48).max(60.0);
    let top = Rect::from_min_size(full.min + vec2(0.0, bar), vec2(full.width(), top_h));
    let bottom = Rect::from_min_max(pos2(full.min.x, top.max.y + 2.0), full.max);

    let changes = m.changes();
    let open = m.session.unresolved();
    let mut act: Option<Choice> = None;
    let (mut save, mut postpone, mut reject, mut take_remote, mut go) = (false, false, false, false, 0isize);
    let cur_changes = changes.contains(&m.cur);
    ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_size(full.min, vec2(full.width(), bar)).shrink2(vec2(10.0, 5.0))), |ui| {
        ui.horizontal(|ui| {
            let msg = if open > 0 { RichText::new(format!("{open} conflict{} to resolve", if open == 1 { "" } else { "s" })).color(t.deleted) } else { RichText::new("All conflicts resolved. Review the result, then save.").color(t.added) };
            ui.label(msg);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                save = ui.add_enabled(open == 0, egui::Button::new("Save Result")).on_disabled_hover_text("Resolve every conflict first").clicked();
                postpone = ui.button("Postpone").on_hover_text("Close the merge view. Your version and the merge stay available.").clicked();
                take_remote = ui.button("Discard My Changes…").clicked();
                reject = ui.button("Reject Automatic Changes").on_hover_text("Reset changes that were combined automatically to the original text").clicked();
            });
        });
        ui.horizontal(|ui| {
            if ui.button("◀").on_hover_text("Previous change").clicked() { go = -1; }
            if ui.button("▶").on_hover_text("Next change").clicked() { go = 1; }
            let n = changes.iter().position(|c| *c == m.cur).map_or(0, |i| i + 1);
            ui.label(RichText::new(format!("{n} / {}", changes.len())).color(t.muted));
            let chosen = m.session.chunks.get(m.cur).and_then(|c| c.choice);
            for (l, c) in [("Mine", Choice::Local), ("Theirs", Choice::Remote), ("Mine, then Theirs", Choice::LocalThenRemote), ("Theirs, then Mine", Choice::RemoteThenLocal), ("Original", Choice::Base)] {
                if ui.add_enabled(cur_changes, egui::Button::new(l).selected(chosen == Some(c))).clicked() { act = Some(c); }
            }
            if ui.add_enabled(cur_changes && chosen.is_none(), egui::Button::new("Accept As Edited")).on_hover_text("Keep what the result shows for this change").clicked() { act = Some(Choice::Manual); }
        });
    });

    // Both source panes and the result.
    let half = (top.width() / 2.0).floor();
    let rects = [Rect::from_min_size(top.min, vec2(half - 1.0, top.height())), Rect::from_min_max(top.min + vec2(half + 1.0, 0.0), top.max)];
    let names = ["Mine — open in Relay".to_string(), format!("Theirs — now on {machine}")];
    let mut opt = crate::commands::plain_options(&t, &s);
    (opt.minimap, opt.read_only, opt.syntax, opt.autocomplete) = (false, true, &syntax, false);
    let before = [m.views[0].scroll.y, m.views[1].scroll.y];
    let mut clicked = None;
    for side in 0..2 {
        let r = title(ui, rects[side], &names[side], &t);
        let chunks = &m.session.chunks;
        let cur = m.cur;
        let bg = |l: usize| {
            let (i, c) = chunks.iter().enumerate().rev().find(|(_, c)| l >= c.starts[side + 1])?;
            let n = count(if side == 0 { &c.local } else { &c.remote });
            if l >= c.starts[side + 1] + n { return None; }
            chunk_color(c, side + 1, &t).map(|k| if i == cur { k.lerp_to_gamma(t.text, 0.10) } else { k })
        };
        let b = if side == 0 { &mut m.local } else { &mut m.remote };
        let out = ui.scope_builder(UiBuilder::new().max_rect(r), |ui| editor::show(ui, egui::Id::unique(("merge", id, side)), b, &mut m.views[side], &Decor { line_bg: Some(&bg), ..Default::default() }, &opt)).inner;
        if out.response.clicked() { let l = b.line_of(b.main().head); clicked = Some((side + 1, l)); }
    }
    // Scrolling one source moves the other to the matching place.
    for side in 0..2 {
        if m.views[side].scroll.y != before[side] && m.views[1 - side].scroll.y == before[1 - side] {
            let y = m.views[side].scroll.y;
            if let Some(c) = m.chunk_at(side + 1, y as usize).map(|i| &m.session.chunks[i]) { m.views[1 - side].scroll.y = c.starts[2 - side] as f32 + (y - c.starts[side + 1] as f32); }
            ui.ctx().request_repaint();
        }
    }
    let r = title(ui, bottom, "Result — edit freely", &t);
    let marks: Vec<(Range<usize>, Color32, usize)> = m.session.chunks.iter().zip(&m.session.ranges).enumerate().filter(|(_, (c, r))| c.kind != ChunkKind::Same && !r.is_empty()).map(|(i, (c, r))| {
        let k = match c.choice { None => tint(t.deleted, &t), Some(_) if c.kind == ChunkKind::Conflict => tint(t.accent, &t), _ => tint(if c.base.is_empty() { t.added } else { t.modified }, &t) };
        (m.result.line_of(r.start)..m.result.line_of(r.end - 1) + 1, k, i)
    }).collect();
    let bg = |l: usize| marks.iter().find(|x| x.0.contains(&l)).map(|x| x.1);
    opt.read_only = false;
    let out = ui.scope_builder(UiBuilder::new().max_rect(r), |ui| editor::show(ui, egui::Id::unique(("merge", id, 2)), &mut m.result, &mut m.views[2], &Decor { line_bg: Some(&bg), ..Default::default() }, &opt)).inner;
    if out.response.clicked() {
        let l = m.result.line_of(m.result.main().head);
        if let Some(x) = marks.iter().find(|x| x.0.contains(&l)) { m.cur = x.2; }
    }
    m.sync();

    if let Some((side, l)) = clicked && let Some(i) = m.chunk_at(side, l) && changes.contains(&i) { m.cur = i; }
    if go != 0 && !changes.is_empty() {
        let next = if go > 0 { changes.iter().find(|c| **c > m.cur).or(changes.first()) } else { changes.iter().rev().find(|c| **c < m.cur).or(changes.last()) };
        m.cur = *next.unwrap();
        m.reveal();
    }
    if let Some(c) = act {
        let was_open = m.session.chunks[m.cur].choice.is_none();
        let i = m.cur;
        m.choose(i, c);
        // Continue with the next open conflict.
        if was_open && let Some(n) = m.session.chunks.iter().position(|c| c.choice.is_none()) { m.cur = n; m.reveal(); }
    }
    if reject {
        for i in changes { if m.session.chunks[i].kind != ChunkKind::Conflict { m.choose(i, Choice::Base); } }
    }
    a.docs.get_mut(&id).unwrap().merge = Some(m);
    if save {
        let l = a.docs[&id].d.location.clone().map(|l| a.describe(&l)).unwrap_or_default();
        a.confirm("Save merged result?", format!("This writes the result to\n{l}\n\nBoth versions stay in local history. If the file changes again before saving, nothing is overwritten."), "Save", move |a| a.finish_merge(id));
    }
    if postpone { postpone_merge(a, id); }
    if take_remote {
        a.confirm("Discard your changes?", "The document will show the version from its machine. Your version stays in local history.", "Discard Mine", move |a| {
            let Some(d) = a.docs.get_mut(&id) else { return };
            let (Some(c), Some(l)) = (d.d.conflict.take(), d.d.location.clone()) else { return };
            if let Ok(b) = relay_core::text::encode(&d.d.buffer.text(), &d.d.format) && let Err(e) = a.history.record(&l, &b, "local") { a.docs.get_mut(&id).unwrap().d.conflict = Some(c); return a.error(format!("Your version could not be kept in local history, so nothing was changed: {e}")); }
            let d = a.docs.get_mut(&id).unwrap();
            d.merge = None;
            d.d.pending = None;
            d.d.buffer.set_text(&c.remote_text);
            let r = d.d.buffer.revision();
            d.d.buffer.mark_saved(r);
            (d.d.base, d.d.base_text) = (Some(c.remote), c.remote_text);
            a.sync_doc(id);
        });
    }
}

/// Leaves the merge view. The conflict stays recorded, so saving reopens it.
fn postpone_merge(a: &mut App, id: DocId) {
    if let Some(d) = a.docs.get_mut(&id) { d.postponed = d.merge.take(); }
    a.note("Merge postponed. Save the file to continue it.");
}

// ---- two-way diff -------------------------------------------------------

/// An older text compared with an open document.
pub struct DiffTab { pub title: String, old: Buffer, pub doc: DocId, views: [View; 2], new: Buffer, version: u64, hunks: Vec<Hunk> }

impl DiffTab {
    pub fn new(title: String, old: String, doc: DocId) -> Self {
        Self { title, old: Buffer::new(&old), doc, views: Default::default(), new: Buffer::new(""), version: u64::MAX, hunks: vec![] }
    }
}

pub fn show_diff(a: &mut App, ui: &mut Ui, x: &mut DiffTab) {
    let (t, s) = (a.theme.clone(), a.settings.clone());
    let Some(d) = a.docs.get(&x.doc) else { ui.label(RichText::new("  The document has been closed.").color(t.muted)); return };
    if x.version != d.d.buffer.version {
        let first = x.version == u64::MAX;
        x.version = d.d.buffer.version;
        let (old, new) = (x.old.text(), d.d.buffer.text());
        x.hunks = diff(&lines(&old), &lines(&new));
        x.new = Buffer::new(&new);
        if first && let Some(h) = x.hunks.first() {
            x.views[0].scroll.y = h.base.start.saturating_sub(5) as f32;
            x.views[1].scroll.y = h.new.start.saturating_sub(5) as f32;
        }
    }
    let syntax = d.d.syntax.clone();
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let mut restore = false;
    ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_size(full.min, vec2(full.width(), 28.0)).shrink2(vec2(10.0, 3.0))), |ui| ui.horizontal(|ui| {
        ui.label(RichText::new(if x.hunks.is_empty() { "No differences".into() } else { format!("{} change(s)", x.hunks.len()) }).color(t.muted));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| restore = ui.add_enabled(!x.hunks.is_empty(), egui::Button::new("Use Left Version")).on_hover_text("Replaces the open text; can be undone").clicked());
    }));
    let area = Rect::from_min_max(full.min + vec2(0.0, 28.0), full.max);
    let half = (area.width() / 2.0).floor();
    let rects = [Rect::from_min_size(area.min, vec2(half - 1.0, area.height())), Rect::from_min_max(area.min + vec2(half + 1.0, 0.0), area.max)];
    let mut opt = crate::commands::plain_options(&t, &s);
    (opt.minimap, opt.read_only, opt.syntax, opt.autocomplete) = (false, true, &syntax, false);
    let before = [x.views[0].scroll.y, x.views[1].scroll.y];
    for side in 0..2 {
        let r = title(ui, rects[side], if side == 0 { &x.title } else { "Current text" }, &t);
        let hunks = &x.hunks;
        let bg = |l: usize| hunks.iter().find(|h| if side == 0 { h.base.contains(&l) } else { h.new.contains(&l) }).map(|h| tint(if h.base.is_empty() { t.added } else if h.new.is_empty() { t.deleted } else { t.modified }, &t));
        let b = if side == 0 { &mut x.old } else { &mut x.new };
        ui.scope_builder(UiBuilder::new().max_rect(r), |ui| editor::show(ui, ui.scope_id().with(side), b, &mut x.views[side], &Decor { line_bg: Some(&bg), ..Default::default() }, &opt));
    }
    for side in 0..2 {
        if x.views[side].scroll.y != before[side] && x.views[1 - side].scroll.y == before[1 - side] {
            let y = x.views[side].scroll.y;
            let shift = x.hunks.iter().take_while(|h| (if side == 0 { h.base.start } else { h.new.start }) as f32 <= y).last()
                .map_or(0.0, |h| if side == 0 { h.new.end as f32 - h.base.end as f32 } else { h.base.end as f32 - h.new.end as f32 });
            x.views[1 - side].scroll.y = (y + shift).max(0.0);
            ui.ctx().request_repaint();
        }
    }
    if restore && let Some(d) = a.docs.get_mut(&x.doc) && d.merge.is_none() { let t = x.old.text(); d.d.buffer.set_text(&t); }
}
