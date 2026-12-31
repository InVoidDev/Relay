//! The file explorer: machines, folders and files in one compact tree.

use crate::app::{App, How, Transfer};
use crate::icons::{self, Icon};
use crate::theme::Theme;
use egui::{Align2, Color32, FontId, Key, Rect, RichText, Sense, Ui, vec2};
use relay_core::git::FileStatus;
use relay_core::machine::{Entry, Kind};
use relay_core::ssh::ConnState;
use relay_core::transfer::{self, Progress};
use relay_core::{Location, MachineId, path};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Default)]
pub struct Tree {
    dirs: HashMap<Location, Result<Vec<Entry>, String>>,
    loading: HashSet<Location>,
    /// Folder times at the last look, and whether the listing is newer beyond doubt.
    seen: HashMap<Location, (u64, bool)>,
    polling: bool,
    pub reveal: Option<Location>,
    pub selected: Option<Location>,
    /// Copied or cut files.
    clip: Option<(Location, bool)>,
}

#[derive(Clone, Copy)]
enum Action { Connect, Home, Browse }

#[derive(Clone)]
enum Row {
    Heading(&'static str),
    Untitled(u64, String),
    Machine(MachineId),
    Item { at: Location, dir: bool, depth: usize, root: bool, symlink: bool },
    Message { text: String, depth: usize, error: bool },
    Action { text: &'static str, machine: MachineId, what: Action },
}

const H: f32 = 21.0;

pub fn status_color(t: &Theme, s: FileStatus) -> Color32 {
    match s {
        FileStatus::Added | FileStatus::Untracked => t.added,
        FileStatus::Modified => t.modified,
        FileStatus::Deleted | FileStatus::Conflict => t.deleted,
        FileStatus::Ignored => t.faint,
    }
}
pub fn state_color(t: &Theme, s: &ConnState) -> Color32 {
    match s { ConnState::Online => t.added, ConnState::Connecting | ConnState::Retrying { .. } => t.modified, ConnState::Offline { error: Some(_) } => t.deleted, _ => t.faint }
}
pub fn state_text(s: &ConnState) -> String {
    match s {
        ConnState::Online => "Connected".into(), ConnState::Connecting => "Connecting…".into(),
        ConnState::Retrying { error, wait } => format!("{error}; retrying in {wait} s"),
        ConnState::Offline { error: Some(e) } => format!("Offline: {e}"), ConnState::Offline { .. } => "Offline".into(),
    }
}

impl App {
    pub fn refresh_dir(&mut self, l: Location) {
        if !self.engine.state(&l.machine).online() || !self.tree.loading.insert(l.clone()) { return; }
        let m = self.engine.machine(&l.machine);
        self.task(async move { let r = m.list(&l.path).await; (l, r) }, |a, (l, r)| {
            a.tree.loading.remove(&l);
            match r {
                Ok(e) => {
                    let first = !matches!(a.tree.dirs.get(&l), Some(Ok(_)));
                    if first && e.iter().any(|e| e.name == ".git") { a.refresh_repo(l.clone()); }
                    a.tree.dirs.insert(l, Ok(e));
                }
                // Keep showing the last known content while disconnected.
                Err(relay_core::FsError::Disconnected) => {}
                // The folder is gone; its parent no longer lists it either.
                Err(relay_core::FsError::NotFound) if a.ws.roots().all(|r| r != l) => { a.tree.dirs.remove(&l); a.ws.layout.expanded.remove(&l); }
                Err(e) => { let e = match e { relay_core::FsError::PermissionDenied => "You may not read this folder".into(), relay_core::FsError::NotFound => "This folder does not exist".into(), e => e.to_string() }; a.tree.dirs.insert(l, Err(e)); }
            }
        });
    }
    /// Reloads every visible folder, optionally of one machine only.
    pub fn refresh_tree(&mut self, only: Option<&MachineId>) {
        let mut v: Vec<Location> = self.ws.roots().chain(self.ws.layout.expanded.iter().cloned()).collect();
        v.sort();
        v.dedup();
        for l in v.into_iter().filter(|l| only.is_none_or(|m| l.machine == *m)) { self.refresh_dir(l); }
        for r in self.git.keys().filter(|l| only.is_none_or(|m| l.machine == *m)).cloned().collect::<Vec<_>>() { self.refresh_repo(r); }
    }
    /// Adds a server to the workspace and connects to it.
    pub fn join(&mut self, id: &MachineId) {
        self.ws.member_mut(id);
        self.ws.layout.collapsed_machines.remove(id);
        self.ws.layout.sidebar = true;
        if self.engine.state(id).online() { self.show_home_if_empty(id); } else { self.connect(id); }
    }
    /// A server without chosen folders shows the user's home folder.
    pub fn show_home_if_empty(&mut self, id: &MachineId) {
        if self.ws.members.iter().any(|m| m.machine == *id && m.roots.is_empty()) { self.add_home(id, true); }
    }
    fn add_home(&mut self, id: &MachineId, only_if_empty: bool) {
        let (m, id) = (self.engine.machine(id), id.clone());
        self.task(async move { m.home().await }, move |a, r| match r {
            // The answer may come after the user chose a folder.
            Ok(_) if only_if_empty && !a.ws.members.iter().any(|m| m.machine == id && m.roots.is_empty()) => {}
            Ok(p) => a.add_root(Location::new(id, p)),
            Err(relay_core::FsError::Disconnected) => {}
            Err(e) => { let t = a.engine.title(&id); a.error(format!("Cannot find the home folder on {t}: {e}")); }
        });
    }
    /// Folders whose content is on display.
    fn visible_dirs(&self) -> Vec<Location> {
        fn add(a: &App, l: Location, v: &mut Vec<Location>) {
            if !a.ws.layout.expanded.contains(&l) { return; }
            if let Some(Ok(e)) = a.tree.dirs.get(&l) { for e in e.iter().filter(|e| e.kind == Kind::Dir) { add(a, l.join(&e.name), v); } }
            v.push(l);
        }
        let mut v = Vec::new();
        for m in self.ws.members.iter().filter(|m| !self.ws.layout.collapsed_machines.contains(&m.machine) && self.engine.state(&m.machine).online()) {
            for r in &m.roots { add(self, Location::new(m.machine.clone(), r.path.clone()), &mut v); }
        }
        v
    }
    /// Lists folders again whose modification time moved, as when a shell
    /// created a file. Unchanged folders cost one small request each.
    pub fn poll_tree(&mut self) {
        if self.tree.polling { return; }
        let dirs: Vec<_> = self.visible_dirs().into_iter().map(|l| (self.engine.machine(&l.machine), l)).collect();
        if dirs.is_empty() { return; }
        self.tree.polling = true;
        self.task(async move {
            let mut t = Vec::new();
            for part in dirs.chunks(64) {
                t.extend(futures::future::join_all(part.iter().map(|(m, l)| async move { (l.clone(), m.stat(&l.path).await.map(|s| s.mtime)) })).await);
            }
            t
        }, |a, times| {
            a.tree.polling = false;
            for (l, t) in times {
                match t {
                    Ok(t) => {
                        // Times have whole seconds: a change right after a listing can
                        // carry the same one, so a moved folder is listed twice.
                        let settled = match a.tree.seen.get(&l) { Some((old, true)) if *old == t => continue, Some((old, false)) if *old == t => true, _ => false };
                        a.tree.seen.insert(l.clone(), (t, settled));
                        a.refresh_dir(l.clone());
                        if a.repo(&l).is_some() { a.refresh_repo_of(&l.join("x")); }
                    }
                    Err(relay_core::FsError::Disconnected) => {}
                    Err(_) => { a.tree.seen.remove(&l); if let Some(p) = l.parent() { a.refresh_dir(p); } a.refresh_dir(l); }
                }
            }
        });
    }
    pub fn expand_to(&mut self, l: &Location) {
        let Some(root) = self.ws.root_of(l) else { return };
        self.ws.layout.collapsed_machines.remove(&l.machine);
        let mut p = l.parent();
        while let Some(d) = p {
            if !d.is_within(&root) { break; }
            if self.ws.layout.expanded.insert(d.clone()) || !self.tree.dirs.contains_key(&d) { self.refresh_dir(d.clone()); }
            p = d.parent();
        }
    }
    /// Moves documents along when their file or a parent folder was renamed.
    fn relocate_docs(&mut self, from: &Location, to: &Location) {
        for d in self.docs.values_mut() {
            let Some(l) = d.d.location.as_mut().filter(|l| l.is_within(from)) else { continue };
            let rest = path::relative(&l.path, &from.path).to_owned();
            *l = if rest.is_empty() { to.clone() } else { to.join(&rest) };
            d.d.title = l.name().to_owned();
        }
        for v in self.panes.iter_mut().flat_map(|p| &mut p.tabs).filter_map(|t| t.viewer_mut()).filter(|v| v.location.is_within(from)) {
            let rest = path::relative(&v.location.path, &from.path).to_owned();
            v.location = if rest.is_empty() { to.clone() } else { to.join(&rest) };
        }
        let moved: Vec<Location> = self.ws.layout.expanded.iter().filter(|e| e.is_within(from)).cloned().collect();
        for e in moved {
            self.ws.layout.expanded.remove(&e);
            let rest = path::relative(&e.path, &from.path).to_owned();
            self.ws.layout.expanded.insert(if rest.is_empty() { to.clone() } else { to.join(&rest) });
        }
    }

    /// Copies or moves `from` into folder `dir`, possibly across machines.
    pub fn transfer(&mut self, from: Location, dir: Location, remove: bool) {
        if self.deny_read_only(&dir) || (remove && self.deny_read_only(&from)) { return; }
        if remove && from.parent().as_ref() == Some(&dir) { return; }
        let id = self.id();
        let progress = Arc::new(Progress::default());
        let label = format!("{} {} → {}", if remove { "Moving" } else { "Copying" }, from.name(), self.engine.title(&dir.machine));
        self.transfers.push(Transfer { id, label, progress: progress.clone() });
        let (s, d) = (self.engine.machine(&from.machine), self.engine.machine(&dir.machine));
        let (f, t) = (from.clone(), dir.clone());
        self.task(async move {
            let name = if remove { f.name().to_owned() } else { transfer::free_name(&*d, &t.path, f.name()).await? };
            let to = t.join(&name);
            if remove { transfer::relocate(s, &f.path, d, &to.path, &progress).await? } else { transfer::copy(s, &f.path, d, &to.path, &progress).await? }
            Ok::<_, relay_core::FsError>(to)
        }, move |a, r| {
            a.transfers.retain(|x| x.id != id);
            match r {
                Ok(to) => { if remove { a.relocate_docs(&from, &to); } a.tree.selected = Some(to.clone()); a.note(format!("{} {}", if remove { "Moved" } else { "Copied" }, to.name())); }
                Err(e) => a.error(format!("{}: {e}", from.name())),
            }
            if let Some(p) = from.parent() { a.refresh_dir(p); }
            a.refresh_dir(dir.clone());
            a.refresh_repo_of(&dir);
        });
    }

    fn create(&mut self, dir: Location, folder: bool) {
        if self.deny_read_only(&dir) { return; }
        self.input(if folder { "New Folder" } else { "New File" }, "Name", "", move |a, name| {
            if !path::is_valid_name(&name) { return a.error("That name is not valid"); }
            let (l, m) = (dir.join(&name), a.engine.machine(&dir.machine));
            let p = l.path.clone();
            a.task(async move { if folder { m.mkdir(&p).await } else { m.create_new(&p, b"", None).await } }, move |a, r| match r {
                Ok(()) => { a.ws.layout.expanded.insert(dir.clone()); a.refresh_dir(dir); if folder { a.tree.selected = Some(l); } else { a.open(l); } }
                Err(e) => a.error(format!("{name}: {e}")),
            });
        });
    }
    fn rename(&mut self, l: Location) {
        if self.deny_read_only(&l) { return; }
        let old = l.name().to_owned();
        self.input("Rename", "New name", &old.clone(), move |a, name| {
            if name == old { return; }
            if !path::is_valid_name(&name) { return a.error("That name is not valid"); }
            let Some(dir) = l.parent() else { return };
            let (to, m) = (dir.join(&name), a.engine.machine(&l.machine));
            let (f, t) = (l.path.clone(), to.path.clone());
            a.task(async move { m.rename(&f, &t).await }, move |a, r| match r {
                Ok(()) => { a.relocate_docs(&l, &to); a.tree.selected = Some(to.clone()); a.refresh_dir(dir); a.refresh_repo_of(&to); }
                Err(e) => a.error(format!("Could not rename {old}: {e}")),
            });
        });
    }
    fn delete(&mut self, l: Location, dir: bool) {
        if self.deny_read_only(&l) { return; }
        let what = if dir { "the folder and everything in it" } else { "the file" };
        let text = format!("This permanently deletes {what}:\n{}\n\nThis cannot be undone.", self.describe(&l));
        self.confirm(&format!("Delete {}?", l.name()), text, "Delete", move |a| a.delete_confirmed(l));
    }
    pub fn delete_confirmed(&mut self, l: Location) {
        let (m, p) = (self.engine.machine(&l.machine), l.path.clone());
        self.task(async move { m.remove_tree(&p).await }, move |a, r| {
            match r {
                Err(e) => a.error(format!("Could not delete {}: {e}", l.name())),
                // Tabs go with their files, unless they hold unsaved work.
                Ok(()) => {
                    let gone = |t: &crate::app::Tab| t.viewer().is_some_and(|v| v.location.is_within(&l)) || t.doc().and_then(|d| a.docs.get(&d)).is_some_and(|d| !d.d.dirty() && !d.d.saving && d.d.location.as_ref().is_some_and(|x| x.is_within(&l)));
                    let tabs: Vec<u64> = a.panes.iter().flat_map(|p| &p.tabs).filter(|t| gone(t)).map(|t| t.id).collect();
                    for t in tabs { a.drop_tab(t); }
                }
            }
            if let Some(p) = l.parent() { a.refresh_dir(p); }
            a.refresh_repo_of(&l);
            for id in a.docs.keys().copied().collect::<Vec<_>>() { a.check(id, false); }
        });
    }
    pub fn disconnect(&mut self, id: &MachineId) { self.ws.connected.remove(id); self.engine.disconnect(id); }
}

fn rows(a: &App) -> Vec<Row> {
    let mut v = Vec::new();
    let untitled: Vec<_> = a.panes.iter().flat_map(|p| &p.tabs).filter_map(|t| t.doc()).filter(|d| a.docs[d].d.location.is_none()).collect::<HashSet<_>>().into_iter().collect();
    if !untitled.is_empty() {
        v.push(Row::Heading("UNSAVED FILES"));
        let mut u = untitled;
        u.sort_unstable();
        for d in u {
            // The first line identifies a scratch file better than a number.
            let doc = &a.docs[&d].d;
            let first: String = doc.buffer.line_text(0).trim().chars().take(40).collect();
            v.push(Row::Untitled(d, if first.is_empty() { doc.title.clone() } else { first }));
        }
    }
    v.push(Row::Heading("FOLDERS"));
    for m in &a.ws.members {
        v.push(Row::Machine(m.machine.clone()));
        if a.ws.layout.collapsed_machines.contains(&m.machine) { continue; }
        for r in &m.roots { push(a, &mut v, Location::new(m.machine.clone(), r.path.clone()), 1, true); }
        let state = a.engine.state(&m.machine);
        let action = |text, what| Row::Action { text, machine: m.machine.clone(), what };
        let message = |text: String, error| Row::Message { text, depth: 1, error };
        match state {
            ConnState::Online if m.roots.is_empty() => { v.push(action("Open Home Folder", Action::Home)); v.push(action("Choose a Folder…", Action::Browse)); }
            ConnState::Online => {}
            ConnState::Connecting => if m.roots.is_empty() { v.push(message("Connecting…".into(), false)) },
            ConnState::Retrying { error, .. } => if m.roots.is_empty() { v.push(message(error, true)) },
            ConnState::Offline { error } => {
                if let Some(e) = error { v.push(message(e, true)); }
                v.push(action("Connect", Action::Connect));
            }
        }
    }
    v
}

/// The explorer as text, for tests.
#[cfg(test)]
pub fn outline(a: &App) -> Vec<String> {
    let at = |depth: usize, s: &str| "  ".repeat(depth) + s;
    rows(a).iter().map(|r| match r {
        Row::Heading(s) => s.to_string(), Row::Untitled(_, s) => s.clone(), Row::Machine(m) => a.engine.title(m),
        Row::Item { at: l, depth, .. } => at(*depth, l.name()), Row::Message { text, depth, .. } => at(*depth, text), Row::Action { text, .. } => at(1, text),
    }).collect()
}

fn push(a: &App, v: &mut Vec<Row>, at: Location, depth: usize, root: bool) {
    let open = a.ws.layout.expanded.contains(&at);
    v.push(Row::Item { at: at.clone(), dir: true, depth, root, symlink: false });
    if !open { return; }
    match a.tree.dirs.get(&at) {
        Some(Ok(e)) if e.iter().all(|e| !a.settings.show_hidden && e.name.starts_with('.')) => v.push(Row::Message { text: if e.is_empty() { "Empty" } else { "Only hidden files" }.into(), depth: depth + 1, error: false }),
        Some(Ok(e)) => for e in e.iter().filter(|e| a.settings.show_hidden || !e.name.starts_with('.')) {
            let l = at.join(&e.name);
            if e.kind == Kind::Dir { push(a, v, l, depth + 1, false); } else { v.push(Row::Item { at: l, dir: false, depth: depth + 1, root: false, symlink: e.symlink }); }
        },
        Some(Err(e)) => v.push(Row::Message { text: e.clone(), depth: depth + 1, error: true }),
        None if a.engine.state(&at.machine).online() => v.push(Row::Message { text: "Loading…".into(), depth: depth + 1, error: false }),
        None => v.push(Row::Message { text: "Offline".into(), depth: depth + 1, error: false }),
    }
}

pub fn show(a: &mut App, ui: &mut Ui) {
    let t = a.theme.clone();
    let rows = rows(a);
    let active = a.location().cloned();
    let active_id = a.doc_id();
    let reveal = a.tree.reveal.as_ref().and_then(|l| rows.iter().position(|r| matches!(r, Row::Item { at, .. } if at == l)));
    let mut todo: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
    ui.spacing_mut().item_spacing.y = 0.0;
    let area = egui::ScrollArea::vertical().auto_shrink(false).show_viewport(ui, |ui, view| {
        ui.set_height(rows.len() as f32 * H + 30.0);
        let top = ui.max_rect().min;
        let w = ui.max_rect().width();
        if let Some(i) = reveal {
            let y = i as f32 * H;
            if y < view.min.y + H || y > view.max.y - 2.0 * H { ui.scroll_to_rect(Rect::from_min_size(top + vec2(0.0, y), vec2(w, H)), Some(egui::Align::Center)); }
        }
        let first = (view.min.y / H) as usize;
        let last = ((view.max.y / H) as usize + 1).min(rows.len());
        for (i, row) in rows.iter().enumerate().take(last).skip(first) {
            let r = Rect::from_min_size(top + vec2(0.0, i as f32 * H), vec2(w, H));
            draw(a, ui, &t, r, i, row, active.as_ref(), active_id, &mut todo);
        }
    });
    if reveal.is_some() || a.tree.reveal.as_ref().is_some_and(|l| a.ws.root_of(l).is_none()) { a.tree.reveal = None; }
    // Free space below the tree.
    let rest = Rect::from_min_max(egui::pos2(area.inner_rect.min.x, area.inner_rect.min.y + rows.len() as f32 * H - area.state.clamped_offset().y), area.inner_rect.max);
    if rest.height() > 0.0 {
        let r = ui.interact(rest, ui.scope_id().with("rest"), Sense::click());
        r.context_menu(|ui| {
            if ui.button("Add Folder…").clicked() { crate::commands::run(a, crate::keys::Cmd::AddFolder); ui.close(); }
            if ui.button("Add Server…").clicked() { crate::commands::run(a, crate::keys::Cmd::ConnectServer); ui.close(); }
        });
    }
    if a.ws.members.is_empty() {
        let mut u = ui.new_child(egui::UiBuilder::new().max_rect(rest.shrink(14.0)));
        u.label(RichText::new("This workspace is empty.").color(t.muted));
        if u.button("Add Folder…").clicked() { todo.push(Box::new(|a| crate::commands::run(a, crate::keys::Cmd::AddFolder))); }
        if u.button("Connect to Server…").clicked() { todo.push(Box::new(|a| crate::commands::run(a, crate::keys::Cmd::ConnectServer))); }
    }
    for f in todo { f(a); }
    if ui.memory(|m| m.focused().is_none()) && a.dialogs.is_empty() && let Some(l) = a.tree.selected.clone() {
        if ui.input(|i| i.key_pressed(Key::F2)) { a.rename(l.clone()); }
        if ui.input(|i| i.key_pressed(Key::Delete)) { let d = a.tree.dirs.contains_key(&l); a.delete(l, d); }
    }
}

type Todo = Vec<Box<dyn FnOnce(&mut App)>>;

#[allow(clippy::too_many_arguments)]
fn draw(a: &mut App, ui: &mut Ui, t: &Theme, r: Rect, i: usize, row: &Row, active: Option<&Location>, active_id: Option<u64>, todo: &mut Todo) {
    let font = FontId::proportional(12.5);
    let p = ui.painter().with_clip_rect(r.intersect(ui.clip_rect()));
    let c = r.center().y;
    let icon = |i: Icon, x: f32, size: f32, col: Color32| icons::paint(&p, Rect::from_center_size(egui::pos2(r.min.x + x, c), vec2(size, size)), i, col);
    match row {
        Row::Heading(s) => { p.text(egui::pos2(r.min.x + 10.0, c + 1.0), Align2::LEFT_CENTER, s, FontId::proportional(10.5), t.muted); }
        Row::Message { text, depth, error } => { p.text(egui::pos2(r.min.x + 24.0 + *depth as f32 * 12.0, c), Align2::LEFT_CENTER, text, FontId::proportional(11.5), if *error { t.deleted } else { t.faint }); }
        Row::Action { text, machine, what } => {
            let resp = ui.interact(r, ui.scope_id().with(("action", i)), Sense::click());
            if resp.hovered() { p.rect_filled(r, 0.0, t.hover); ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
            p.text(egui::pos2(r.min.x + 40.0, c), Align2::LEFT_CENTER, text, FontId::proportional(12.0), t.accent);
            let (m, what) = (machine.clone(), *what);
            if resp.clicked() { todo.push(Box::new(move |a| match what { Action::Connect => a.join(&m), Action::Home => a.add_home(&m, false), Action::Browse => a.browse_folder(Some(Location::new(m, ""))) })); }
        }
        Row::Untitled(d, name) => {
            let resp = ui.interact(r, ui.scope_id().with(("untitled", d)), Sense::click());
            if active_id == Some(*d) { p.rect_filled(r, 0.0, t.selected); } else if resp.hovered() { p.rect_filled(r, 0.0, t.hover); }
            let x = Rect::from_center_size(egui::pos2(r.min.x + 15.0, c), vec2(16.0, 16.0));
            let close = ui.interact(x, ui.scope_id().with(("close", d)), Sense::click());
            icons::paint(&p, x.shrink(3.0), if close.hovered() || resp.hovered() { Icon::Close } else { Icon::Dot }, t.muted);
            p.text(egui::pos2(r.min.x + 28.0, c), Align2::LEFT_CENTER, name, font, t.text);
            let d = *d;
            if close.clicked() {
                todo.push(Box::new(move |a| if let Some((p, i)) = a.panes.iter().enumerate().find_map(|(p, x)| Some((p, x.tabs.iter().position(|t| t.doc() == Some(d))?))) { a.close_tab(p, i) }));
            } else if resp.clicked() { todo.push(Box::new(move |a| a.show_doc(d))); }
        }
        Row::Machine(m) => {
            let resp = ui.interact(r, ui.scope_id().with(("machine", m)), Sense::click());
            if resp.hovered() { p.rect_filled(r, 0.0, t.hover); }
            let shut = a.ws.layout.collapsed_machines.contains(m);
            icon(if shut { Icon::ChevronRight } else { Icon::ChevronDown }, 13.0, 9.0, t.muted);
            icon(if m.is_local() { Icon::Laptop } else { Icon::Server }, 28.0, 14.0, t.accent);
            let name = p.text(egui::pos2(r.min.x + 40.0, c), Align2::LEFT_CENTER, a.engine.title(m), font, t.text);
            if !m.is_local() {
                let s = a.engine.state(m);
                p.circle_filled(egui::pos2(name.max.x + 9.0, c + 1.0), 3.0, state_color(t, &s));
                if a.engine.host(&m.0).is_some_and(|h| h.read_only) { icons::paint(&p, Rect::from_center_size(egui::pos2(name.max.x + 22.0, c), vec2(10.0, 10.0)), Icon::Lock, t.muted); }
                resp.clone().on_hover_text(state_text(&s));
            }
            let m = m.clone();
            if resp.clicked() { let m = m.clone(); todo.push(Box::new(move |a| if !a.ws.layout.collapsed_machines.remove(&m) { a.ws.layout.collapsed_machines.insert(m); })); }
            resp.context_menu(|ui| machine_menu(a, ui, &m, todo));
        }
        Row::Item { at, dir, depth, root, symlink } => {
            let resp = ui.interact(r, ui.scope_id().with(("item", i, at)), Sense::click_and_drag());
            let sel = active == Some(at) || a.tree.selected.as_ref() == Some(at);
            if active == Some(at) { p.rect_filled(r, 0.0, t.selected); } else if sel || resp.hovered() { p.rect_filled(r, 0.0, t.hover); }
            let x = r.min.x + 12.0 + *depth as f32 * 12.0;
            if *dir { icon(if a.ws.layout.expanded.contains(at) { Icon::ChevronDown } else { Icon::ChevronRight }, x - r.min.x + 1.0, 9.0, t.muted); }
            let git = a.git_status(at, *dir);
            let name = if *root && relay_core::path::name(&at.path).is_empty() { "/" } else { at.name() };
            let open = a.find_doc(at).map(|d| &a.docs[&d].d);
            let color = git.map_or(if *root { t.text } else { t.text.gamma_multiply(0.92) }, |s| status_color(t, s));
            let g = p.text(egui::pos2(x + 11.0, c), Align2::LEFT_CENTER, name, font, color);
            if *symlink { p.text(egui::pos2(g.max.x + 5.0, c), Align2::LEFT_CENTER, "↗", FontId::proportional(10.0), t.faint); }
            if *root && a.ws.is_read_only(at) { icons::paint(&p, Rect::from_center_size(egui::pos2(g.max.x + 11.0, c), vec2(10.0, 10.0)), Icon::Lock, t.muted); }
            if open.is_some_and(|d| d.dirty()) { p.circle_filled(egui::pos2(r.max.x - 11.0, c), 3.0, t.accent); }
            if *root { resp.clone().on_hover_text(a.describe(at)); }

            if resp.drag_started() && !*root { resp.dnd_set_drag_payload(at.clone()); }
            let into = if *dir { Some(at.clone()) } else { at.parent() };
            if let Some(into) = into {
                if resp.dnd_hover_payload::<Location>().is_some_and(|l| *l != *at) { p.rect_stroke(r.shrink(1.0), 3.0, egui::Stroke::new(1.0, t.accent), egui::StrokeKind::Inside); }
                if let Some(l) = resp.dnd_release_payload::<Location>().filter(|l| **l != *at && l.parent().as_ref() != Some(&into) && !into.is_within(l)) {
                    todo.push(Box::new(move |a| {
                        let text = format!("{}\n→ {}", a.describe(&l), a.describe(&into));
                        let (l2, i2) = ((*l).clone(), into.clone());
                        a.dialogs.push(crate::dialogs::Dialog::Confirm { title: format!("Transfer {}?", l.name()), text, buttons: vec![
                            ("Copy".into(), Box::new(move |a: &mut App| a.transfer(l2, i2, false))), ("Move".into(), Box::new(move |a: &mut App| a.transfer((*l).clone(), into, true))) ] });
                    }));
                }
            }
            let l = at.clone();
            if resp.clicked() {
                let (dir, twice) = (*dir, resp.double_clicked());
                todo.push(Box::new(move |a| {
                    a.tree.selected = Some(l.clone());
                    if !dir { a.open_with(l, How { temporary: !twice, ..Default::default() }) } else if !a.ws.layout.expanded.remove(&l) { a.ws.layout.expanded.insert(l.clone()); a.refresh_dir(l); }
                }));
            }
            resp.context_menu(|ui| item_menu(a, ui, at, *dir, *root, todo));
        }
    }
}

fn item(ui: &mut Ui, label: &str, enabled: bool, todo: &mut Todo, f: impl FnOnce(&mut App) + 'static) {
    if ui.add_enabled(enabled, egui::Button::new(label)).clicked() { todo.push(Box::new(f)); ui.close(); }
}

fn machine_menu(a: &App, ui: &mut Ui, m: &MachineId, todo: &mut Todo) {
    let on = a.engine.state(m).online();
    let k = || m.clone();
    if !m.is_local() {
        let busy = !matches!(a.engine.state(m), ConnState::Offline { .. });
        let (x, y, z) = (k(), k(), k());
        item(ui, "Connect", !busy, todo, move |a| a.join(&x));
        item(ui, "Disconnect", busy, todo, move |a| a.disconnect(&y));
        item(ui, "Reconnect", busy, todo, move |a| { a.engine.disconnect(&z); let z2 = z.clone(); a.blocking(|| std::thread::sleep(std::time::Duration::from_millis(150)), move |a, ()| a.connect(&z2)); });
        ui.separator();
    }
    let (x, y) = (k(), k());
    item(ui, "Add Folder…", true, todo, move |a| { a.connect(&x); a.browse_folder(Some(Location::new(x, ""))) });
    let (h, f) = (k(), k());
    item(ui, "Show Home Folder", on, todo, move |a| a.add_home(&h, false));
    if !(m.is_local() && cfg!(windows)) { item(ui, "Show Whole File System", on, todo, move |a| a.add_root(Location::new(f, "/"))); }
    ui.separator();
    item(ui, "Open Terminal", true, todo, move |a| crate::terminal_view::open(a, y, None));
    let r = k();
    item(ui, "Refresh", on, todo, move |a| a.refresh_tree(Some(&r)));
    ui.separator();
    if !m.is_local() { let x = k(); item(ui, "Configure Server…", true, todo, move |a| { let h = a.engine.host(&x.0); a.show_servers(h) }); }
    let x = k();
    item(ui, "Remove from Workspace", true, todo, move |a| { a.ws.remove_machine(&x); if !x.is_local() { a.disconnect(&x); } });
}

fn item_menu(a: &App, ui: &mut Ui, at: &Location, dir: bool, root: bool, todo: &mut Todo) {
    let on = a.engine.state(&at.machine).online();
    let rw = on && !a.read_only(at);
    let folder = if dir { at.clone() } else { at.parent().unwrap_or(at.clone()) };
    let k = || at.clone();
    if !dir { let l = k(); item(ui, "Open", true, todo, move |a| a.open(l)); let l = k(); item(ui, "Open to the Side", true, todo, move |a| { a.go_to_side(); a.open_here(vec![l]) }); ui.separator(); }
    let f = folder.clone(); item(ui, "New File…", rw, todo, move |a| a.create(f, false));
    let f = folder.clone(); item(ui, "New Folder…", rw, todo, move |a| a.create(f, true));
    ui.separator();
    if !root {
        let l = k(); item(ui, "Rename…", rw, todo, move |a| a.rename(l));
        let l = k(); item(ui, "Cut", rw, todo, move |a| a.tree.clip = Some((l, true)));
    }
    let l = k(); item(ui, "Copy", on, todo, move |a| a.tree.clip = Some((l, false)));
    if let Some((l, cut)) = a.tree.clip.clone() { let f = folder.clone(); item(ui, &format!("Paste “{}”", l.name()), rw, todo, move |a| { if cut { a.tree.clip = None; } a.transfer(l, f, cut) }); }
    let l = k(); item(ui, "Copy Path", true, todo, move |a| a.ctx.copy_text(l.path));
    ui.menu_button("Copy to Machine", |ui| {
        let mut ids = vec![MachineId::local()];
        ids.extend(a.engine.hosts().into_iter().map(|h| MachineId(h.id)));
        for id in ids {
            let l = k();
            item(ui, &a.engine.title(&id), on, todo, move |a| {
                a.connect(&id);
                a.dialogs.push(crate::dialogs::Dialog::Browse(crate::dialogs::Browse::new(crate::dialogs::Purpose::CopyTo(l.name().to_owned()), Some(Location::new(id, "")), Box::new(move |a, d| a.transfer(l, d, false)))));
                a.browse_refresh();
            });
        }
    });
    ui.separator();
    let f = folder.clone(); item(ui, "Open Terminal Here", true, todo, move |a| crate::terminal_view::open(a, f.machine.clone(), Some(f.path)));
    let f = folder.clone(); item(ui, "Find in Folder…", true, todo, move |a| {
        crate::commands::run(a, crate::keys::Cmd::FindInFiles);
        if let Some(crate::app::TabKind::Search(s)) = a.tab_mut().map(|t| &mut t.kind) { s.scope = Some(f); }
    });
    if dir { let l = k(); item(ui, "Refresh", on, todo, move |a| { a.refresh_dir(l.clone()); a.refresh_repo(l) }); }
    ui.separator();
    if root {
        let ro = a.ws.is_read_only(at);
        let l = k(); item(ui, if ro { "Allow Changes" } else { "Mark Read-Only" }, true, todo, move |a| for r in a.ws.member_mut(&l.machine).roots.iter_mut().filter(|r| r.path == l.path) { r.read_only = !ro; });
        if let Some(p) = at.parent() { item(ui, "Show Parent Folder", on, todo, move |a| a.add_root(p)); }
        let l = k(); item(ui, "Remove Folder from Workspace", true, todo, move |a| a.ws.remove_root(&l));
    } else { let l = k(); item(ui, "Delete…", rw, todo, move |a| a.delete(l, dir)); }
}
