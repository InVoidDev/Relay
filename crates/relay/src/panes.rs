//! Editor panes: splitting, closing and moving tabs between them.
//!
//! `App::split` holds the arrangement; its leaves are indices into `App::panes`.

use crate::app::{App, Pane, TabKind};
use crate::commands::focus_editor;
use relay_core::layout::{Area, Split};

/// Panes do not become smaller than this by splitting or dragging.
pub const MIN: f32 = 110.0;

impl App {
    /// Divides the focused pane and shows its document in the new half too.
    pub fn split_pane(&mut self, rows: bool) {
        let Some(new) = self.add_pane(rows) else { return self.note("This pane is too small to split") };
        let copy = self.doc_id().map(|d| (d, self.tab().map_or(0.0, |t| t.view.scroll.y)));
        let view = self.tab().and_then(|t| t.viewer()).map(|v| v.location.clone()).and_then(|l| self.viewer_copy(&l));
        self.pane = new;
        if let Some((d, y)) = copy { let mut t = self.new_tab(TabKind::Doc(d)); t.view.scroll.y = y; self.push_tab(t); }
        if let Some(t) = view { self.push_tab(t); }
    }
    /// Adds an empty pane beside the focused one and returns its index.
    fn add_pane(&mut self, rows: bool) -> Option<usize> {
        let area = self.split.place(self.pane_area).0[self.pane];
        if (if rows { area.h } else { area.w }) < 2.0 * MIN { return None; }
        let new = self.panes.len();
        self.split.split(self.pane, rows, new);
        self.panes.push(Pane::default());
        Some(new)
    }
    /// Moves a tab into a new pane beside `pane`.
    pub fn split_off(&mut self, tab: u64, pane: usize, rows: bool, before: bool) {
        let new = self.panes.len();
        self.split.insert(pane, rows, new, before);
        self.panes.push(Pane::default());
        self.move_tab(tab, new, 0);
    }
    /// The pane after (or before) the focused one in reading order.
    pub fn neighbour(&self, next: bool) -> usize {
        let order = self.split.panes();
        let (n, i) = (order.len(), order.iter().position(|p| *p == self.pane).unwrap_or(0));
        order[(i + if next { 1 } else { n - 1 }) % n]
    }
    /// Focuses another pane for opening something, creating one if necessary.
    pub fn go_to_side(&mut self) {
        self.pane = if self.panes.len() > 1 { self.neighbour(true) } else { self.add_pane(false).unwrap_or(self.pane) };
    }
    /// Takes an empty pane out of the arrangement.
    pub fn remove_pane(&mut self, i: usize) {
        if self.panes.len() < 2 { return; }
        // Its neighbour takes over the focus.
        let order = self.split.panes();
        let at = order.iter().position(|p| *p == i).unwrap_or(0);
        let next = if self.pane == i { order[if at > 0 { at - 1 } else { 1 }] } else { self.pane };
        self.panes.remove(i);
        self.split.remove(i);
        self.pane = if next > i { next - 1 } else { next };
    }
    /// Closes a pane; its tabs move to the neighbour, so nothing is lost.
    pub fn close_pane(&mut self, i: usize) {
        if self.panes.len() < 2 { return; }
        let tabs = std::mem::take(&mut self.panes[i].tabs);
        self.pane = i;
        self.remove_pane(i);
        self.adopt(tabs);
        focus_editor(self);
        self.on_tab_shown();
    }
    pub fn single_pane(&mut self) {
        let order = self.split.panes();
        let tabs: Vec<_> = order.into_iter().filter(|p| *p != self.pane).collect::<Vec<_>>().into_iter().flat_map(|p| std::mem::take(&mut self.panes[p].tabs)).collect();
        self.panes = vec![std::mem::take(&mut self.panes[self.pane])];
        (self.pane, self.split) = (0, Split::default());
        self.adopt(tabs);
        focus_editor(self);
        self.on_tab_shown();
    }
    /// Appends tabs to the focused pane, except documents it already shows.
    fn adopt(&mut self, tabs: Vec<crate::app::Tab>) {
        let p = &mut self.panes[self.pane];
        // A pane has one temporary tab at most.
        for mut t in tabs { t.temporary = false; let twin = p.tabs.iter().any(|x| t.doc().is_some() && x.doc() == t.doc() || t.viewer().is_some_and(|v| x.shows(&v.location))); if !twin { p.tabs.push(t); } }
    }
    pub fn move_to_next_pane(&mut self) {
        let p = self.pane;
        if self.panes[p].tabs.is_empty() { return; }
        let to = if self.panes.len() > 1 { self.neighbour(true) } else { match self.add_pane(false) { Some(n) => n, None => return } };
        let id = self.panes[p].tabs[self.panes[p].active].id;
        let at = self.panes[to].tabs.len();
        self.move_tab(id, to, at);
        focus_editor(self);
    }
    /// Moves a tab to a position in a pane; a pane left empty closes.
    pub fn move_tab(&mut self, id: u64, pane: usize, to: usize) {
        let Some((p, i)) = self.panes.iter().enumerate().find_map(|(p, x)| Some((p, x.tabs.iter().position(|t| t.id == id)?))) else { return };
        if pane >= self.panes.len() { return; }
        let mut t = self.panes[p].tabs.remove(i);
        // Arranging a tab is a sign that it should stay.
        t.temporary = false;
        let from = &mut self.panes[p];
        if from.active > i || from.active >= from.tabs.len() { from.active = from.active.saturating_sub(1); }
        // The moved tab takes the place of one with the same document.
        let twin = self.panes[pane].tabs.iter().position(|x| t.doc().is_some() && x.doc() == t.doc() || t.viewer().is_some_and(|v| x.shows(&v.location)));
        if let Some(k) = twin { self.panes[pane].tabs.remove(k); }
        let to = to - usize::from(twin.is_some_and(|k| k < to));
        let at = to.min(self.panes[pane].tabs.len());
        self.panes[pane].tabs.insert(at, t);
        (self.panes[pane].active, self.pane) = (at, pane);
        if self.panes[p].tabs.is_empty() { self.remove_pane(p); }
        self.on_tab_shown();
    }
}

pub fn area(r: egui::Rect) -> Area { Area { x: r.min.x, y: r.min.y, w: r.width(), h: r.height() } }
pub fn rect(a: Area) -> egui::Rect { egui::Rect::from_min_size(egui::pos2(a.x, a.y), egui::vec2(a.w, a.h)) }
