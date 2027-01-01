//! Workspaces side by side: switching between them, and their order.
//!
//! The visible workspace lives in the fields of `App`. Every other one that was
//! visited waits in a `Room` with its tabs, splits, explorer, terminals and
//! build, so nothing ends or is lost by switching. Documents stay in `App::docs`
//! whatever workspace shows them, which lets saves and reloads go on.

use crate::app::{App, Pane, Tab};
use crate::find::FindBar;
use crate::sidebar::Tree;
use crate::terminal_view::{Build, TermTab};
use crate::theme::Theme;
use egui::{Rect, Sense, Ui, pos2, vec2};
use relay_core::document::Document;
use relay_core::git::RepoStatus;
use relay_core::layout::Split;
use relay_core::workspace::Workspace;
use relay_core::{Location, MachineId};
use std::collections::HashMap;

pub struct Room {
    pub ws: Workspace,
    pub panes: Vec<Pane>,
    pub pane: usize,
    pub split: Split,
    pub tree: Tree,
    pub git: HashMap<Location, RepoStatus>,
    pub terms: Vec<TermTab>,
    pub term_active: usize,
    pub build: Option<Build>,
    pub find: Option<FindBar>,
    pub closed: Vec<Location>,
}

impl Room {
    fn new(ws: Workspace) -> Self {
        Self { ws, panes: vec![Pane::default()], pane: 0, split: Split::default(), tree: Tree::default(), git: HashMap::new(), terms: vec![], term_active: 0, build: None, find: None, closed: vec![] }
    }
}

impl App {
    fn swap(&mut self, r: &mut Room) {
        use std::mem::swap;
        swap(&mut self.ws, &mut r.ws);
        swap(&mut self.panes, &mut r.panes);
        swap(&mut self.pane, &mut r.pane);
        swap(&mut self.split, &mut r.split);
        swap(&mut self.tree, &mut r.tree);
        swap(&mut self.git, &mut r.git);
        swap(&mut self.terms, &mut r.terms);
        swap(&mut self.term_active, &mut r.term_active);
        swap(&mut self.build, &mut r.build);
        swap(&mut self.find, &mut r.find);
        swap(&mut self.closed, &mut r.closed);
    }
    /// Does something in a waiting workspace as if it were the visible one.
    pub fn inside(&mut self, id: &str, f: impl FnOnce(&mut App)) {
        let Some(mut r) = self.rooms.remove(id) else { return };
        self.swap(&mut r);
        let visible = r.ws.id.clone();
        self.rooms.insert(visible.clone(), r);
        f(self);
        let mut r = self.rooms.remove(&visible).unwrap();
        self.swap(&mut r);
        self.rooms.insert(id.into(), r);
    }

    /// The tabs of all workspaces.
    pub fn all_tabs(&self) -> impl Iterator<Item = &Tab> { self.panes.iter().chain(self.rooms.values().flat_map(|r| &r.panes)).flat_map(|p| &p.tabs) }
    pub fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> { self.panes.iter_mut().chain(self.rooms.values_mut().flat_map(|r| &mut r.panes)).flat_map(|p| &mut p.tabs) }
    pub fn all_terms(&self) -> impl Iterator<Item = &TermTab> { self.terms.iter().chain(self.rooms.values().flat_map(|r| &r.terms)) }
    pub fn all_terms_mut(&mut self) -> impl Iterator<Item = &mut TermTab> { self.terms.iter_mut().chain(self.rooms.values_mut().flat_map(|r| &mut r.terms)) }
    pub fn all_builds_mut(&mut self) -> impl Iterator<Item = &mut Build> { self.build.iter_mut().chain(self.rooms.values_mut().filter_map(|r| r.build.as_mut())) }
    pub fn all_ws_mut(&mut self) -> impl Iterator<Item = &mut Workspace> { std::iter::once(&mut self.ws).chain(self.rooms.values_mut().map(|r| &mut r.ws)) }
    /// The waiting workspace with such a tab, unless the visible one has one too.
    pub fn elsewhere(&self, is: impl Fn(&Tab) -> bool) -> Option<String> {
        if self.panes.iter().flat_map(|p| &p.tabs).any(&is) { return None; }
        self.rooms.values().find(|r| r.panes.iter().flat_map(|p| &p.tabs).any(&is)).map(|r| r.ws.id.clone())
    }
    /// Whether the visible or a waiting workspace contains this machine.
    pub fn in_use(&self, m: &MachineId) -> bool { std::iter::once(&self.ws).chain(self.rooms.values().map(|r| &r.ws)).any(|w| w.members.iter().any(|x| x.machine == *m)) }

    pub fn create_workspace(&mut self, name: String) {
        let ws = Workspace { name, ..Default::default() };
        self.spaces.push((ws.id.clone(), ws.name.clone()));
        self.enter(Room::new(ws), true);
    }
    pub fn switch_to(&mut self, id: &str) {
        if self.ws.id == id { return; }
        if let Some(r) = self.rooms.remove(id) { return self.enter(r, false); }
        match self.store.load(id) {
            Some(w) => self.enter(Room::new(w), true),
            None => self.error("This workspace cannot be read"),
        }
    }
    fn enter(&mut self, mut r: Room, fresh: bool) {
        self.save_session();
        self.tree.pause();
        (self.hunk_popup, self.drag, self.term_focus, self.web_focus) = (None, None, false, false);
        egui::DragAndDrop::clear_payload(&self.ctx);
        self.swap(&mut r);
        self.rooms.insert(r.ws.id.clone(), r);
        if fresh {
            self.restore_layout(false);
            if self.settings.reconnect_at_startup { for m in self.ws.connected.clone() { self.connect(&m); } }
        } else {
            self.refresh_tree(None);
            self.on_tab_shown();
        }
        for m in self.ws.members.iter().map(|m| m.machine.clone()).collect::<Vec<_>>() { if self.engine.state(&m).online() { self.show_home_if_empty(&m); } }
        let shown: Vec<u64> = self.panes.iter().filter_map(|p| p.tabs.get(p.active)?.doc()).collect();
        for d in shown { self.check(d, false); self.refresh_doc_git(d); }
        self.check_visible_views();
        crate::commands::focus_editor(self);
        self.save_session();
        self.ctx.request_repaint();
    }

    pub fn rename_workspace(&mut self, id: &str, name: String) {
        if let Some(s) = self.spaces.iter_mut().find(|s| s.0 == id) { s.1 = name.clone(); }
        if self.ws.id == id { self.ws.name = name; self.save_session(); }
        else if let Some(r) = self.rooms.get_mut(id) { r.ws.name = name; self.save_rooms(); }
        else if let Some(w) = self.store.load(id) && let Err(e) = self.store.save(&Workspace { name, ..w }) { self.error(e.to_string()); }
    }
    pub fn ask_rename(&mut self, id: String) {
        let old = self.spaces.iter().find(|s| s.0 == id).map(|s| s.1.clone()).unwrap_or_default();
        self.input("Rename workspace", "Name", &old, move |a, n| a.rename_workspace(&id, n));
    }
    /// Moves a workspace to another position among the indicators.
    pub fn order_workspace(&mut self, id: &str, to: usize) {
        let Some(i) = self.spaces.iter().position(|s| s.0 == id) else { return };
        let s = self.spaces.remove(i);
        self.spaces.insert(to.min(self.spaces.len()), s);
        self.save_global();
    }
    pub fn ask_delete(&mut self, id: String) {
        let name = self.spaces.iter().find(|s| s.0 == id).map(|s| s.1.clone()).unwrap_or_default();
        let terms = if self.ws.id == id { Some(&self.terms) } else { self.rooms.get(&id).map(|r| &r.terms) };
        let live = terms.into_iter().flatten().filter(|t| t.term.as_ref().is_some_and(|t| !t.exited())).count();
        let mut text = format!("Delete the workspace “{name}”? Its files are not touched, and unsaved text moves to the next workspace.");
        if live > 0 { text.push_str(&format!(" {live} running terminal{} will be ended.", if live == 1 { "" } else { "s" })); }
        let build = if self.ws.id == id { self.build.as_ref() } else { self.rooms.get(&id).and_then(|r| r.build.as_ref()) };
        if build.is_some_and(|b| b.running) { text.push_str(" The running build will be cancelled."); }
        self.confirm("Delete workspace?", text, "Delete", move |a| a.delete_workspace(&id));
    }
    pub fn delete_workspace(&mut self, id: &str) {
        if self.ws.id == id {
            let i = self.spaces.iter().position(|s| s.0 == id).unwrap_or(0);
            match self.spaces.get(i + 1).or(i.checked_sub(1).and_then(|i| self.spaces.get(i))).map(|s| s.0.clone()) {
                Some(next) => self.switch_to(&next),
                None => self.create_workspace("Default".into()),
            }
            // It stays if there is nowhere to go.
            if self.ws.id == id { return; }
        }
        let mut kept = 0;
        if let Some(r) = self.rooms.remove(id) {
            for mut t in r.panes.into_iter().flat_map(|p| p.tabs) {
                let Some(d) = t.doc().filter(|d| !self.all_tabs().any(|t| t.doc() == Some(*d))) else { continue };
                if self.docs.get(&d).is_some_and(|d| (d.d.dirty() || d.d.saving) && !(d.d.location.is_none() && d.d.buffer.is_empty())) {
                    t.temporary = false;
                    self.panes[self.pane].tabs.push(t);
                    kept += 1;
                } else { self.forget_doc(d); }
            }
            for t in &r.terms { crate::terminal_view::end_session(self, t); }
            if let Some(b) = &r.build { b.cancel(); }
            for m in r.ws.members { if !m.machine.is_local() && !self.in_use(&m.machine) { self.engine.disconnect(&m.machine); } }
        } else if let Some(w) = self.store.load(id) {
            // Never visited since the start: what was unsaved is in the recovery files.
            for t in w.layout.panes.into_iter().flat_map(|p| p.tabs) {
                if self.docs.values().any(|d| d.d.key == t.key) { continue; }
                if let Some(s) = self.recovery.load(&t.key) { self.recovered_tab(Document::restore(s)); kept += 1; }
            }
        }
        self.spaces.retain(|s| s.0 != id);
        // First the new home of unsaved text is recorded, then the old one goes.
        self.save_session();
        self.save_global();
        self.store.delete(id);
        if kept > 0 { self.info(format!("{kept} unsaved file{} moved to this workspace", if kept == 1 { "" } else { "s" })); }
    }
    /// Writes down the waiting workspaces, too.
    pub fn save_rooms(&mut self) {
        self.rooms_changed = false;
        for id in self.rooms.keys().cloned().collect::<Vec<_>>() {
            self.inside(&id, |a| { a.capture_layout(); if let Err(e) = a.store.save(&a.ws) { log::warn!("cannot save workspace: {e}"); } });
        }
    }
}

/// Height of the strip with the indicators.
pub const STRIP: f32 = 20.0;

/// One dot per workspace, centred in `r`.
pub fn dots(a: &mut App, ui: &mut Ui, r: Rect, t: &Theme) {
    let n = a.spaces.len();
    let step = 14f32.min((r.width() - 12.0) / n as f32);
    let left = r.center().x - step * n as f32 / 2.0;
    let mut todo: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
    for (i, (id, name)) in a.spaces.iter().enumerate() {
        let cell = Rect::from_min_size(pos2(left + i as f32 * step, r.min.y), vec2(step, r.height()));
        let resp = ui.interact(cell, egui::Id::unique(("workspace", id)), Sense::click_and_drag());
        let on = a.ws.id == *id;
        let (k, sel) = (crate::motion::hover(ui.ctx(), resp.id, resp.hovered() || resp.dragged()), crate::motion::slide(ui.ctx(), resp.id.with("on"), on));
        let size = egui::lerp(2.5 + 0.3 * k..=3.5, sel);
        let color = t.faint.lerp_to_gamma(t.muted, k).lerp_to_gamma(t.text, sel);
        ui.painter().circle_filled(cell.center(), size, color);
        if resp.clicked() { let id = id.clone(); todo.push(Box::new(move |a| a.switch_to(&id))); }
        if resp.dragged_by(egui::PointerButton::Primary) && let Some(p) = resp.interact_pointer_pos() {
            let to = (((p.x - left) / step).max(0.0) as usize).min(n - 1);
            if to != i { let id = id.clone(); todo.push(Box::new(move |a| a.order_workspace(&id, to))); }
        }
        resp.context_menu(|ui| {
            let mut item = |ui: &mut Ui, l: &str, on: bool, f: Box<dyn FnOnce(&mut App)>| if ui.add_enabled(on, egui::Button::new(l)).clicked() { todo.push(f); ui.close(); };
            let k = || id.clone();
            let (b, c, d, e) = (k(), k(), k(), k());
            item(ui, "New Workspace…", true, Box::new(|a| crate::commands::run(a, crate::keys::Cmd::NewWorkspace)));
            item(ui, "Rename…", true, Box::new(move |a| a.ask_rename(b)));
            ui.separator();
            item(ui, "Move Left", i > 0, Box::new(move |a| a.order_workspace(&c, i - 1)));
            item(ui, "Move Right", i + 1 < n, Box::new(move |a| a.order_workspace(&d, i + 1)));
            ui.separator();
            item(ui, "Delete…", true, Box::new(move |a| a.ask_delete(e)));
        });
        resp.on_hover_text(name);
    }
    for f in todo { f(a); }
}
