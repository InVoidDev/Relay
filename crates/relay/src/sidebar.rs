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
    pub dirs: HashMap<Location, Result<Vec<Entry>, String>>,
    /// Folders being listed, and whether they changed since that began.
    loading: HashMap<Location, bool>,
    /// Folder times at the last look, and whether the listing is newer beyond doubt.
    seen: HashMap<Location, (u64, bool)>,
    polling: bool,
    pub reveal: Option<Location>,
    pub selected: Vec<Location>,
    /// Where a selection with Shift starts.
    anchor: Option<Location>,
    /// Copied or cut files.
    clip: Option<(Vec<Location>, bool)>,
    /// The folder that dragged files would go into, and since when.
    over: Option<(Location, f64)>,
}

impl Tree {
    /// Forgets what is under way, as nobody waits for it any more.
    pub fn pause(&mut self) { self.loading.clear(); (self.polling, self.over) = (false, None); }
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
        if !self.engine.state(&l.machine).online() || self.tree.loading.get_mut(&l).map(|again| *again = true).is_some() { return; }
        self.tree.loading.insert(l.clone(), false);
        let m = self.engine.machine(&l.machine);
        let w = self.ws.id.clone();
        self.task(async move { let r = m.list(&l.path).await; (l, r) }, move |a, (l, r)| {
            if a.ws.id != w { return; }
            if a.tree.loading.remove(&l) == Some(true) { a.refresh_dir(l.clone()); }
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
        let (m, id, w) = (self.engine.machine(id), id.clone(), self.ws.id.clone());
        self.task(async move { m.home().await }, move |a, r| match r {
            _ if a.ws.id != w => {}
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
        let w = self.ws.id.clone();
        self.task(async move {
            let mut t = Vec::new();
            for part in dirs.chunks(64) {
                t.extend(futures::future::join_all(part.iter().map(|(m, l)| async move { (l.clone(), m.stat(&l.path).await.map(|s| s.mtime)) })).await);
            }
            t
        }, move |a, times| {
            if a.ws.id != w { return; }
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
        let there = |l: &Location| { let rest = path::relative(&l.path, &from.path); if rest.is_empty() { to.clone() } else { to.join(rest) } };
        for d in self.docs.values_mut() {
            let Some(l) = d.d.location.as_mut().filter(|l| l.is_within(from)) else { continue };
            *l = there(l);
            d.d.title = l.name().to_owned();
        }
        for v in self.all_tabs_mut().filter_map(|t| t.viewer_mut()).filter(|v| v.location.is_within(from)) {
            v.location = there(&v.location);
        }
        for (ws, tree) in std::iter::once((&mut self.ws, &mut self.tree)).chain(self.rooms.values_mut().map(|r| (&mut r.ws, &mut r.tree))) {
            ws.layout.expanded = std::mem::take(&mut ws.layout.expanded).into_iter().map(|e| if e.is_within(from) { there(&e) } else { e }).collect();
            tree.dirs = std::mem::take(&mut tree.dirs).into_iter().map(|(l, d)| (if l.is_within(from) { there(&l) } else { l }, d)).collect();
            // A folder of the workspace may be inside of the moved one.
            if from.machine != to.machine { ws.marks.retain(|m| !m.at.is_within(from)); continue; }
            for m in ws.marks.iter_mut().filter(|m| m.at.is_within(from)) { m.at = there(&m.at); }
            for r in ws.members.iter_mut().filter(|m| m.machine == from.machine).flat_map(|m| &mut m.roots) {
                let l = Location::new(from.machine.clone(), r.path.clone());
                if l.is_within(from) { r.path = there(&l).path; }
            }
        }
        self.rooms_changed = !self.rooms.is_empty();
    }

    /// Whether this file is on its way to another place.
    pub fn is_moving(&self, l: &Location) -> bool { self.transfers.iter().any(|t| t.moving.iter().any(|m| l.is_within(m))) }

    /// Whether something must stay where it is, for itself or for what is in it.
    fn fixed(&self, l: &Location) -> bool { self.read_only(l) || self.ws.read_only_inside(l).is_some() }

    /// Files were dropped on a folder: within a machine they move; between
    /// machines the user decides.
    fn drop_files(&mut self, items: Vec<Location>, dir: Location) {
        if self.deny_read_only(&dir) { return; }
        if items.iter().all(|l| l.machine == dir.machine) { return self.transfer(items, dir, true); }
        let fixed = items.iter().any(|l| self.fixed(l));
        let mut text = names(&items);
        text.push_str(&format!("\n\n→ {}", self.describe(&dir)));
        if fixed { text.push_str("\n\nThe original is read-only and can only be copied."); }
        let (what, i, d) = (count(&items), items.clone(), dir.clone());
        let mut buttons: Vec<crate::dialogs::Button> = vec![("Copy".into(), Box::new(move |a: &mut App| a.transfer(i, d, false)))];
        if !fixed { buttons.push(("Move".into(), Box::new(move |a: &mut App| a.transfer(items, dir, true)))); }
        self.dialogs.push(crate::dialogs::Dialog::Confirm { title: format!("{} {what}?", if fixed { "Copy" } else { "Move or copy" }), text, buttons });
    }

    /// Copies or moves files and folders into `dir`, possibly across machines.
    /// Nothing is overwritten: copies get a free name, moves ask.
    pub fn transfer(&mut self, items: Vec<Location>, dir: Location, remove: bool) { self.transfer_as(items, dir, remove, !remove, transfer::Links::Refuse); }

    fn transfer_as(&mut self, items: Vec<Location>, dir: Location, remove: bool, rename: bool, links: transfer::Links) {
        let mut items = topmost(items);
        if remove { items.retain(|l| l.parent().as_ref() != Some(&dir)); }
        if items.is_empty() || self.deny_read_only(&dir) { return; }
        for l in &items {
            if dir.is_within(l) { return self.error(format!("“{}” cannot be put into itself", l.name())); }
            if remove && self.deny_whole(l) { return; }
            if self.is_moving(l) { return self.error(format!("“{}” is already being moved", l.name())); }
        }
        if remove && let Some(d) = self.docs.values().find(|d| d.d.saving && d.d.location.as_ref().is_some_and(|x| items.iter().any(|l| x.is_within(l)))) {
            return self.error(format!("{} is still being saved. Try again in a moment.", d.d.title));
        }
        let id = self.id();
        let again = dir.clone();
        let progress = Arc::new(Progress::default());
        let label = format!("{} {} → {}", if remove { "Moving" } else { "Copying" }, count(&items), self.engine.title(&dir.machine));
        self.transfers.push(Transfer { id, label, progress: progress.clone(), moving: if remove { items.clone() } else { vec![] }, since: std::time::Instant::now() });
        let work: Vec<_> = items.iter().map(|l| (self.engine.machine(&l.machine), l.clone())).collect();
        let (d, t, post) = (self.engine.machine(&dir.machine), dir.clone(), self.poster());
        self.task(async move {
            let (mut done, mut taken, mut errors, mut linked) = (vec![], vec![], vec![], vec![]);
            for (s, f) in work {
                let r = async {
                    let to = t.join(&if rename { transfer::free_name(&*d, &t.path, f.name()).await? } else { f.name().to_owned() });
                    if remove { transfer::relocate(s, &f.path, d.clone(), &to.path, links, &progress).await? } else { transfer::copy(s, &f.path, d.clone(), &to.path, links, &progress).await? }
                    Ok(to)
                }.await;
                match r {
                    Ok(to) => {
                        done.push(to.clone());
                        // At once, so that nobody looks for the file at its old place.
                        if remove { post(Box::new(move |a| { a.relocate_docs(&f, &to); a.moved(id, Some(&f)); })); }
                    }
                    Err(relay_core::FsError::Exists) if remove => taken.push(f),
                    Err(relay_core::FsError::Links(l)) if links == transfer::Links::Refuse => linked.push((f, l)),
                    Err(e) => errors.push((f, e)),
                }
                if progress.cancel.load(std::sync::atomic::Ordering::Relaxed) { break; }
            }
            (done, taken, errors, linked, progress.cancel.load(std::sync::atomic::Ordering::Relaxed))
        }, move |a, (done, taken, mut errors, linked, cancelled)| {
            a.moved(id, None);
            a.transfers.retain(|x| x.id != id);
            if cancelled { errors.retain(|e| e.1 != relay_core::FsError::Other("cancelled".into())); a.note(format!("Cancelled after {} of {}", done.len(), items.len())); }
            else if !done.is_empty() { a.note(format!("{} {} to {}", if remove { "Moved" } else { "Copied" }, count(&done), if dir.name().is_empty() { "/" } else { dir.name() })); }
            if !errors.is_empty() {
                let mut text: Vec<String> = errors.iter().take(4).map(|(l, e)| format!("{}: {e}", l.name())).collect();
                if errors.len() > 4 { text.push(format!("and {} more", errors.len() - 4)); }
                a.error(text.join("\n"));
            }
            if !done.is_empty() { a.tree.selected = done; }
            for p in items.iter().filter_map(|l| l.parent()).chain([dir.clone()]).collect::<HashSet<_>>() { a.refresh_repo_of(&p.join("x")); a.refresh_dir(p); }
            if !taken.is_empty() {
                let one = taken.len() == 1;
                let title = if one { format!("“{}” already exists", taken[0].name()) } else { format!("{} files already exist", taken.len()) };
                let text = format!("{}\n\n{} has {} of the same name. Nothing was replaced. To keep both, the moved {} a new name.", names(&taken), a.describe(&dir), if one { "an item" } else { "items" }, if one { "one gets" } else { "ones get" });
                a.dialogs.push(crate::dialogs::Dialog::Confirm { title, text, buttons: vec![("Keep Both".into(), Box::new(move |a: &mut App| a.transfer_as(taken, dir, true, true, links)))] });
            }
            if !linked.is_empty() { a.ask_links(linked, again, remove, rename); }
        });
    }
    /// Links in the copied folders lead elsewhere, perhaps to private files.
    fn ask_links(&mut self, linked: Vec<(Location, Vec<String>)>, dir: Location, remove: bool, rename: bool) {
        let all: Vec<String> = linked.iter().flat_map(|(l, v)| v.iter().map(move |x| if x == l.name() { x.clone() } else { format!("{}/{x}", l.name()) })).collect();
        let mut text = format!("These links lead to other places, whose files may be private:\n\n{}", all.iter().take(8).map(|l| format!("•  {}", l.chars().take(100).collect::<String>())).collect::<Vec<_>>().join("\n"));
        if all.len() > 8 { text.push_str(&format!("\n•  and {} more", all.len() - 8)); }
        text.push_str("\n\nNothing of this was copied yet. The links can be left out, or files can be copied from where they lead. Links to folders are never followed.");
        if remove { text.push_str(" If links are left out, the original stays."); }
        let items: Vec<Location> = linked.iter().map(|x| x.0.clone()).collect();
        let (i, d) = (items.clone(), dir.clone());
        let mut buttons: Vec<crate::dialogs::Button> = vec![("Copy Their Files".into(), Box::new(move |a: &mut App| a.transfer_as(i, d, remove, rename, transfer::Links::Follow)))];
        // Nothing would be left of something that is a link itself.
        if linked.iter().all(|(l, v)| v.as_slice() != [l.name().to_owned()]) { buttons.push(("Leave Links Out".into(), Box::new(move |a: &mut App| a.transfer_as(items, dir, remove, rename, transfer::Links::Leave)))); }
        self.dialogs.push(crate::dialogs::Dialog::Consent { title: "Copy files from elsewhere?".into(), text, buttons });
    }

    /// One file, or everything, of a transfer is at its place; saves that waited can go on.
    fn moved(&mut self, id: u64, one: Option<&Location>) {
        if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) { t.moving.retain(|m| one.is_some_and(|o| o != m)); }
        let ready = |d: &crate::app::Doc| d.resave && !d.d.saving && d.d.location.as_ref().is_some_and(|l| !self.is_moving(l));
        let ids: Vec<u64> = self.docs.iter().filter(|(_, d)| ready(d)).map(|(i, _)| *i).collect();
        for i in ids { self.docs.get_mut(&i).unwrap().resave = false; self.save(i); }
    }

    fn create(&mut self, dir: Location, folder: bool) {
        if self.deny_read_only(&dir) { return; }
        self.input(if folder { "New Folder" } else { "New File" }, "Name", "", move |a, name| {
            if !path::is_valid_name(&name, dir.machine.is_windows()) { return a.error("That name is not valid"); }
            let (l, m) = (dir.join(&name), a.engine.machine(&dir.machine));
            let p = l.path.clone();
            a.task(async move { if folder { m.mkdir(&p).await } else { m.create_new(&p, b"", None).await } }, move |a, r| match r {
                Ok(()) => { a.ws.layout.expanded.insert(dir.clone()); a.refresh_dir(dir); if folder { a.tree.selected = vec![l]; } else { a.open(l); } }
                Err(e) => a.error(format!("{name}: {e}")),
            });
        });
    }
    pub fn rename(&mut self, l: Location) {
        if self.deny_whole(&l) { return; }
        let old = l.name().to_owned();
        self.input("Rename", "New name", &old.clone(), move |a, name| {
            if name == old { return; }
            if !path::is_valid_name(&name, l.machine.is_windows()) { return a.error("That name is not valid"); }
            let Some(dir) = l.parent() else { return };
            let (to, m) = (dir.join(&name), a.engine.machine(&l.machine));
            let (f, t) = (l.path.clone(), to.path.clone());
            a.task(async move { m.rename(&f, &t).await }, move |a, r| match r {
                Ok(()) => { a.relocate_docs(&l, &to); a.tree.selected = vec![to.clone()]; a.refresh_dir(dir); a.refresh_repo_of(&to); }
                Err(e) => a.error(format!("Could not rename {old}: {e}")),
            });
        });
    }
    pub fn delete(&mut self, items: Vec<Location>) {
        let items = topmost(items);
        for l in &items { if self.deny_whole(l) { return; } }
        let Some(first) = items.first() else { return };
        let is_dir = |l: &Location| l.parent().and_then(|p| match self.tree.dirs.get(&p) { Some(Ok(e)) => e.iter().find(|e| e.name == l.name()).map(|e| e.kind == Kind::Dir), _ => None }).unwrap_or(true);
        let (title, what, which) = if items.len() == 1 {
            (format!("Delete {}?", first.name()), if is_dir(first) { "the folder and everything in it" } else { "the file" }, self.describe(first))
        } else { (format!("Delete {} items?", items.len()), if items.iter().any(is_dir) { "these files and folders, with everything in them" } else { "these files" }, names(&items)) };
        let text = format!("This permanently deletes {what}:\n{which}\n\nThis cannot be undone.");
        self.confirm(&title, text, "Delete", move |a| for l in items { a.delete_confirmed(l) });
    }
    pub fn delete_confirmed(&mut self, l: Location) {
        let (m, p) = (self.engine.machine(&l.machine), l.path.clone());
        self.task(async move { m.remove_tree(&p).await }, move |a, r| {
            match r {
                Err(e) => a.error(format!("Could not delete {}: {e}", l.name())),
                // Tabs go with their files, unless they hold unsaved work.
                Ok(()) => {
                    for w in a.all_ws_mut() { w.marks.retain(|m| !m.at.is_within(&l)); }
                    let gone = |t: &crate::app::Tab| t.viewer().is_some_and(|v| v.location.is_within(&l)) || t.doc().and_then(|d| a.docs.get(&d)).is_some_and(|d| !d.d.dirty() && !d.d.saving && d.d.location.as_ref().is_some_and(|x| x.is_within(&l)));
                    let tabs: Vec<u64> = a.all_tabs().filter(|t| gone(t)).map(|t| t.id).collect();
                    for t in tabs { a.drop_tab(t); }
                }
            }
            if let Some(p) = l.parent() { a.refresh_dir(p); }
            a.refresh_repo_of(&l);
            for id in a.docs.keys().copied().collect::<Vec<_>>() { a.check(id, false); }
        });
    }
    pub fn disconnect(&mut self, id: &MachineId) { for w in self.all_ws_mut() { w.connected.remove(id); } self.engine.disconnect(id); }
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
    let mut over = None;
    let area = egui::ScrollArea::vertical().id_salt(&a.ws.id).auto_shrink(false).show_viewport(ui, |ui, view| {
        ui.set_height(rows.len() as f32 * H + 30.0);
        let top = ui.max_rect().min;
        let w = ui.max_rect().width();
        if let Some(i) = reveal {
            let y = i as f32 * H;
            if y < view.min.y + H || y > view.max.y - 2.0 * H { ui.scroll_to_rect(Rect::from_min_size(top + vec2(0.0, y), vec2(w, H)), Some(egui::Align::Center)); }
        }
        // While dragging, the ends of the list scroll it.
        if dragging(ui).is_some() && let Some(p) = ui.input(|i| i.pointer.latest_pos()).filter(|p| ui.clip_rect().contains(*p)) {
            let (up, down) = (ui.clip_rect().min.y + 24.0 - p.y, p.y - ui.clip_rect().max.y + 24.0);
            if up > 0.0 || down > 0.0 { ui.scroll_with_delta(vec2(0.0, if up > 0.0 { up } else { -down } * 0.3)); ui.ctx().request_repaint(); }
        }
        let first = (view.min.y / H) as usize;
        let last = ((view.max.y / H) as usize + 1).min(rows.len());
        for i in first..last {
            let r = Rect::from_min_size(top + vec2(0.0, i as f32 * H), vec2(w, H));
            draw(a, ui, &t, r, i, &rows, active.as_ref(), active_id, &mut todo, &mut over);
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
    drag(a, ui, &t, area.inner_rect, over);
    if ui.memory(|m| m.focused().is_none()) && a.dialogs.is_empty() && !a.tree.selected.is_empty() {
        let v = a.tree.selected.clone();
        if ui.input(|i| i.key_pressed(Key::F2)) && let [l] = &v[..] { a.rename(l.clone()); }
        if ui.input(|i| i.key_pressed(Key::Delete)) { a.delete(v); }
    }
}

type Todo = Vec<Box<dyn FnOnce(&mut App)>>;

#[allow(clippy::too_many_arguments)]
fn draw(a: &mut App, ui: &mut Ui, t: &Theme, r: Rect, i: usize, rows: &[Row], active: Option<&Location>, active_id: Option<u64>, todo: &mut Todo, over: &mut Option<Location>) {
    let font = FontId::proportional(12.5);
    let p = ui.painter().with_clip_rect(r.intersect(ui.clip_rect()));
    let c = r.center().y;
    let icon = |i: Icon, x: f32, size: f32, col: Color32| icons::paint(&p, Rect::from_center_size(egui::pos2(r.min.x + x, c), vec2(size, size)), i, col);
    let arrow = |ui: &Ui, id: egui::Id, open: bool, x: f32| crate::motion::arrow(&p, Rect::from_center_size(egui::pos2(r.min.x + x, c), vec2(9.0, 9.0)), crate::motion::slide(ui.ctx(), id.with("open"), open), t.muted);
    match &rows[i] {
        Row::Heading(s) => { p.text(egui::pos2(r.min.x + 10.0, c + 1.0), Align2::LEFT_CENTER, s, FontId::proportional(10.5), t.muted); }
        Row::Message { text, depth, error } => { p.text(egui::pos2(r.min.x + 24.0 + *depth as f32 * 12.0, c), Align2::LEFT_CENTER, text, FontId::proportional(11.5), if *error { t.deleted } else { t.faint }); }
        Row::Action { text, machine, what } => {
            let resp = ui.interact(r, ui.scope_id().with(("action", i)), Sense::click());
            crate::motion::glow(ui.ctx(), &p, r, 0.0, t.hover, resp.id, resp.hovered());
            if resp.hovered() { ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
            p.text(egui::pos2(r.min.x + 40.0, c), Align2::LEFT_CENTER, text, FontId::proportional(12.0), t.accent);
            let (m, what) = (machine.clone(), *what);
            if resp.clicked() { todo.push(Box::new(move |a| match what { Action::Connect => a.join(&m), Action::Home => a.add_home(&m, false), Action::Browse => a.browse_folder(Some(Location::new(m, ""))) })); }
        }
        Row::Untitled(d, name) => {
            let resp = ui.interact(r, ui.scope_id().with(("untitled", d)), Sense::click());
            if active_id == Some(*d) { p.rect_filled(r, 0.0, t.selected); } else { crate::motion::glow(ui.ctx(), &p, r, 0.0, t.hover, resp.id, resp.hovered()); }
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
            crate::motion::glow(ui.ctx(), &p, r, 0.0, t.hover, resp.id, resp.hovered());
            let shut = a.ws.layout.collapsed_machines.contains(m);
            arrow(ui, resp.id, !shut, 13.0);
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
            let resp = ui.interact(r, ui.scope_id().with(("item", depth, at)), Sense::click_and_drag());
            let (chosen, many) = (a.tree.selected.contains(at), a.tree.selected.len() > 1);
            let sel = active == Some(at) || chosen;
            if if many { chosen } else { active == Some(at) } { p.rect_filled(r, 0.0, t.selected); } else { crate::motion::glow(ui.ctx(), &p, r, 0.0, t.hover, resp.id, sel || resp.hovered()); }
            let x = r.min.x + 12.0 + *depth as f32 * 12.0;
            if *dir { arrow(ui, resp.id, a.ws.layout.expanded.contains(at), x - r.min.x + 1.0); }
            let git = a.git_status(at, *dir);
            let name = if *root && relay_core::path::name(&at.path).is_empty() { "/" } else { at.name() };
            let open = a.find_doc(at).map(|d| &a.docs[&d].d);
            let color = git.map_or(if *root { t.text } else { t.text.gamma_multiply(0.92) }, |s| status_color(t, s));
            let g = p.text(egui::pos2(x + 11.0, c), Align2::LEFT_CENTER, name, font, color);
            if *symlink { p.text(egui::pos2(g.max.x + 5.0, c), Align2::LEFT_CENTER, "↗", FontId::proportional(10.0), t.faint); }
            // Where it begins, and what is excepted from it.
            let (ro, around) = (a.ws.is_read_only(at), !*root && at.parent().is_some_and(|p| a.ws.is_read_only(&p)));
            if ro != around || (ro && *root) { icons::paint(&p, Rect::from_center_size(egui::pos2(g.max.x + if *symlink { 21.0 } else { 11.0 }, c), vec2(10.0, 10.0)), if ro { Icon::Lock } else { Icon::Unlock }, t.muted); }
            if open.is_some_and(|d| d.dirty()) { p.circle_filled(egui::pos2(r.max.x - 11.0, c), 3.0, t.accent); }
            if *root { resp.clone().on_hover_text(a.describe(at)); }

            if resp.drag_started_by(egui::PointerButton::Primary) && !*root {
                // Any of the selected files drags them all along.
                if !chosen { a.tree.selected = vec![at.clone()]; }
                resp.dnd_set_drag_payload(a.tree.selected.iter().filter(|l| a.ws.roots().all(|r| r != **l)).cloned().collect::<Vec<_>>());
            }
            if a.tree.over.as_ref().is_some_and(|o| o.0 == *at) { p.rect_stroke(r.shrink(1.0), 3.0, egui::Stroke::new(1.0, t.accent), egui::StrokeKind::Inside); }
            let into = if *dir { Some(at.clone()) } else { at.parent() };
            let here = ui.input(|i| i.pointer.latest_pos()).is_some_and(|p| r.intersect(ui.clip_rect()).contains(p));
            if let Some(into) = into && here && let Some(v) = dragging(ui)
                && v.iter().any(|l| l.parent().as_ref() != Some(&into)) && !v.iter().any(|l| into.is_within(l)) {
                    *over = Some(into.clone());
                    if resp.dnd_release_payload::<Vec<Location>>().is_some() { todo.push(Box::new(move |a| a.drop_files((*v).clone(), into))); }
                }
            let l = at.clone();
            if resp.clicked() {
                let (dir, twice, m) = (*dir, resp.double_clicked(), ui.input(|i| i.modifiers));
                let from = a.tree.anchor.as_ref().filter(|_| m.shift).and_then(|x| rows.iter().position(|r| matches!(r, Row::Item { at, .. } if at == x)));
                if let Some(j) = from {
                    a.tree.selected = rows[i.min(j)..=i.max(j)].iter().filter_map(|r| if let Row::Item { at, .. } = r { Some(at.clone()) } else { None }).collect();
                } else if m.command {
                    // The file on display counts as selected when more are added.
                    if a.tree.selected.is_empty() && let Some(x) = active { a.tree.selected.push(x.clone()); }
                    if chosen { a.tree.selected.retain(|x| x != at); } else { a.tree.selected.push(l.clone()); }
                    a.tree.anchor = Some(l);
                } else {
                    a.tree.selected = vec![l.clone()];
                    a.tree.anchor = Some(l.clone());
                    todo.push(Box::new(move |a| if !dir { a.open_with(l, How { temporary: !twice, ..Default::default() }) } else if !a.ws.layout.expanded.remove(&l) { a.ws.layout.expanded.insert(l.clone()); a.refresh_dir(l); }));
                }
            }
            if resp.secondary_clicked() && !chosen { a.tree.selected = vec![at.clone()]; }
            resp.context_menu(|ui| item_menu(a, ui, at, *dir, *root, todo));
        }
    }
}

/// Files and folders without those inside of others.
fn topmost(mut v: Vec<Location>) -> Vec<Location> {
    v.sort();
    v.dedup();
    let all = v.clone();
    v.retain(|l| !all.iter().any(|o| o != l && l.is_within(o)));
    v
}
fn count(v: &[Location]) -> String { if let [l] = v { l.name().to_owned() } else { format!("{} items", v.len()) } }
fn names(v: &[Location]) -> String {
    let mut s: Vec<String> = v.iter().take(8).map(|l| l.name().to_owned()).collect();
    if v.len() > 8 { s.push(format!("and {} more", v.len() - 8)); }
    s.join("\n")
}

fn dragging(ui: &Ui) -> Option<Arc<Vec<Location>>> { egui::DragAndDrop::payload::<Vec<Location>>(ui.ctx()) }

/// Shows what is dragged, and opens a folder on which it rests.
fn drag(a: &mut App, ui: &mut Ui, t: &Theme, area: Rect, over: Option<Location>) {
    let now = ui.input(|i| i.time);
    let same = a.tree.over.as_ref().map(|o| &o.0) == over.as_ref();
    if !same { a.tree.over = over.map(|l| (l, now)); ui.ctx().request_repaint(); }
    let (Some(v), Some(p)) = (dragging(ui), ui.input(|i| i.pointer.latest_pos())) else { return };
    if let Some((l, since)) = a.tree.over.clone() && !a.ws.layout.expanded.contains(&l) {
        let left = 0.8 - (now - since);
        if left <= 0.0 { a.ws.layout.expanded.insert(l.clone()); a.refresh_dir(l); } else { ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left)); }
    }
    ui.ctx().set_cursor_icon(if a.tree.over.is_some() { egui::CursorIcon::Grabbing } else if area.contains(p) { egui::CursorIcon::NoDrop } else { egui::CursorIcon::Grabbing });
    let paint = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("file drag")));
    let g = paint.layout_no_wrap(count(&v), FontId::proportional(12.0), t.text);
    let r = Rect::from_min_size(p + vec2(12.0, 6.0), g.size() + vec2(16.0, 8.0));
    paint.rect(r, 4.0, t.raised, egui::Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
    paint.galley(r.min + vec2(8.0, 4.0), g, t.text);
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
    item(ui, "Remove from Workspace", true, todo, move |a| { a.ws.remove_machine(&x); if !x.is_local() && !a.in_use(&x) { a.disconnect(&x); } });
}

fn item_menu(a: &App, ui: &mut Ui, at: &Location, dir: bool, root: bool, todo: &mut Todo) {
    let on = a.engine.state(&at.machine).online();
    let rw = on && !a.read_only(at);
    let folder = if dir { at.clone() } else { at.parent().unwrap_or(at.clone()) };
    let k = || at.clone();
    // The menu of one of several selected files is about all of them.
    let all = if a.tree.selected.len() > 1 && a.tree.selected.contains(at) { topmost(a.tree.selected.clone()) } else { vec![at.clone()] };
    let one = all.len() == 1;
    let free = |a: &App| all.iter().all(|l| a.engine.state(&l.machine).online() && !a.fixed(l) && a.ws.roots().all(|r| r != *l));
    if !dir && one { let l = k(); item(ui, "Open", true, todo, move |a| a.open(l)); let l = k(); item(ui, "Open to the Side", true, todo, move |a| { a.go_to_side(); a.open_here(vec![l]) }); ui.separator(); }
    let f = folder.clone(); item(ui, "New File…", rw, todo, move |a| a.create(f, false));
    let f = folder.clone(); item(ui, "New Folder…", rw, todo, move |a| a.create(f, true));
    ui.separator();
    if !root {
        if one { let l = k(); item(ui, "Rename…", rw && !a.fixed(at), todo, move |a| a.rename(l)); }
        let v = all.clone(); item(ui, "Cut", free(a), todo, move |a| a.tree.clip = Some((v, true)));
    }
    let v = all.clone(); item(ui, "Copy", on, todo, move |a| a.tree.clip = Some((v, false)));
    if let Some((v, cut)) = a.tree.clip.clone() { let f = folder.clone(); let what = if let [l] = &v[..] { format!("“{}”", l.name()) } else { count(&v) }; item(ui, &format!("Paste {what}"), rw, todo, move |a| { if cut { a.tree.clip = None; } a.transfer(v, f, cut) }); }
    let v = all.clone(); item(ui, if one { "Copy Path" } else { "Copy Paths" }, true, todo, move |a| a.ctx.copy_text(v.into_iter().map(|l| l.path).collect::<Vec<_>>().join("\n")));
    ui.menu_button("Copy to Machine", |ui| {
        let mut ids = vec![MachineId::local()];
        ids.extend(a.engine.hosts().into_iter().map(|h| MachineId(h.id)));
        for id in ids {
            let v = all.clone();
            item(ui, &a.engine.title(&id), on, todo, move |a| {
                a.connect(&id);
                a.dialogs.push(crate::dialogs::Dialog::Browse(crate::dialogs::Browse::new(crate::dialogs::Purpose::CopyTo(count(&v)), Some(Location::new(id, "")), Box::new(move |a, d| a.transfer(v, d, false)))));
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
    let ro = a.read_only(at);
    let v = all.clone(); item(ui, if ro { "Allow Changes" } else { "Mark Read-Only" }, !a.server_read_only(at), todo, move |a| a.set_read_only(&v, !ro));
    // Also for marks of files that are not there any more.
    if dir && !ro && a.ws.read_only_inside(at).is_some() { let l = k(); item(ui, "Allow Changes to Everything Inside", true, todo, move |a| { a.ws.allow_all(&l); a.save_session(); }); }
    if root {
        if let Some(p) = at.parent() { item(ui, "Show Parent Folder", on, todo, move |a| a.add_root(p)); }
        let l = k(); item(ui, "Remove Folder from Workspace", true, todo, move |a| a.ws.remove_root(&l));
    } else { let ok = free(a); item(ui, "Delete…", ok, todo, move |a| a.delete(all)); }
}
