//! Application state and everything that is not drawing.

use crate::dialogs::Dialog;
use crate::editor::View;
use crate::find::{FindBar, SearchTab};
use crate::keys::{Cmd, Keymap};
use crate::merge_view::{DiffTab, MergeUi};
use crate::palette::Palette;
use crate::sidebar::Tree;
use crate::terminal_view::{Build, TermTab};
use crate::theme::Theme;
use crate::viewer::{self, Viewer};
use relay_core::document::{Document, Outcome, Reconcile, SaveJob};
use relay_core::engine::{Engine, Event};
use relay_core::git::{FileStatus, GutterHunk, RepoStatus};
use relay_core::highlight::{self, LineSpans};
use relay_core::layout::{Area, Split};
use relay_core::monitor::Metrics;
use relay_core::persist::{self, Dirs};
use relay_core::recovery::{History, Keep, Recovery, Rescue};
use relay_core::settings::{AutoSave, Settings};
use relay_core::ssh::{Auth, ConnState, HostProfile};
use relay_core::transfer::Progress;
use relay_core::workspace::{PaneState, Store, TabState, Workspace};
use relay_core::{FsError, Location, MachineId, sync, text};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

pub type DocId = u64;
pub type Action = Box<dyn FnOnce(&mut App) + Send>;

pub enum Msg {
    Engine(Event),
    Spans(highlight::Response),
    Do(Action),
}

/// An open document plus derived data for display.
pub struct Doc {
    pub d: Document,
    pub spans: Vec<LineSpans>,
    pub spans_gen: u64,
    /// Committed content, when the file is tracked.
    pub git_base: Option<String>,
    pub hunks: Vec<GutterHunk>,
    changed_at: Option<Instant>,
    hunks_stale: bool,
    recover: bool,
    has_recovery: bool,
    checked: Instant,
    /// Caret position for a restored tab that is still being fetched.
    restore_cursor: usize,
    /// The content has not been fetched yet; otherwise an empty document is new.
    waiting: bool,
    checking: bool,
    pub resave: bool,
    /// What to do once everything in the editor is saved, and only then.
    after_save: Vec<Action>,
    /// The user has said that the changes can go.
    discarded: bool,
    /// The last attempt to write a recovery file failed.
    unkept: bool,
    pub merge: Option<MergeUi>,
    /// A merge put aside with its choices.
    pub postponed: Option<MergeUi>,
}

pub enum TabKind { Doc(DocId), View(Box<Viewer>), Diff(Box<DiffTab>), Search(Box<SearchTab>) }

pub struct Tab {
    pub id: u64,
    pub kind: TabKind,
    pub view: View,
    pub preview: bool,
    /// Opened for a look: the next such file replaces it.
    pub temporary: bool,
}

impl Tab {
    pub fn doc(&self) -> Option<DocId> { if let TabKind::Doc(d) = self.kind { Some(d) } else { None } }
}

/// Indices of panes change when others close; `id` does not.
pub struct Pane {
    pub id: u64,
    pub tabs: Vec<Tab>,
    pub active: usize,
    /// How far the tab bar is scrolled, and the tab last brought into view.
    pub scroll: f32,
    pub shown: u64,
}

impl Default for Pane {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self { id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), tabs: vec![], active: 0, scroll: 0.0, shown: 0 }
    }
}

/// How a file is opened.
#[derive(Clone, Copy, Default)]
pub struct How {
    pub line: Option<usize>,
    /// Only for a look, see `Tab::temporary`.
    pub temporary: bool,
    /// In the pane itself, even if another one already shows the file.
    pub here: bool,
    /// The pane to use; without it, the one with the focus.
    pub pane: Option<u64>,
}

pub struct Toast { pub text: String, pub error: bool, pub until: Instant }
pub struct Transfer {
    pub id: u64,
    pub label: String,
    pub progress: Arc<Progress>,
    /// Files whose place is about to change.
    pub moving: Vec<Location>,
    pub since: Instant,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Global { workspace: String, order: Vec<String>, recent: Vec<Location>, window: Option<[f32; 2]>, trust: Vec<Trust> }

/// Something the user has allowed for a folder, once and for all. If it depends
/// on more, like programs that would run, `what` lists what was shown.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Trust { kind: String, place: Location, #[serde(default)] what: Vec<String> }

pub struct App {
    pub ctx: egui::Context,
    pub engine: Arc<Engine>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    highlighter: mpsc::Sender<highlight::Msg>,
    pub settings: Settings,
    pub themes: Vec<Theme>,
    pub theme: Theme,
    pub keymap: Keymap,
    pub store: Store,
    pub recovery: Arc<Recovery>,
    pub history: Arc<History>,
    pub rescue: Arc<Rescue>,
    global: Global,
    /// The visible workspace; `rooms` has the others visited so far, `spaces`
    /// the ids and names of all in their order.
    pub ws: Workspace,
    pub rooms: HashMap<String, crate::rooms::Room>,
    pub spaces: Vec<(String, String)>,
    pub rooms_changed: bool,
    pub docs: BTreeMap<DocId, Doc>,
    pub panes: Vec<Pane>,
    pub pane: usize,
    next_id: u64,
    untitled: usize,
    pub closed: Vec<Location>,
    opening: HashMap<Location, How>,
    /// The file last asked for only to look at; earlier ones are not shown any more.
    peek: Option<Location>,
    /// Opens waiting for a connection.
    queued: Vec<(Location, How)>,
    pub tree: Tree,
    pub git: HashMap<Location, RepoStatus>,
    pub metrics: HashMap<MachineId, Metrics>,
    pub terms: Vec<TermTab>,
    pub term_active: usize,
    pub term_focus: bool,
    /// The keyboard belongs to a previewed page.
    pub web_focus: bool,
    pub build: Option<Build>,
    pub build_choice: HashMap<String, String>,
    pub palette: Option<Palette>,
    pub index: HashMap<Location, Arc<Vec<String>>>,
    pub find: Option<FindBar>,
    pub dialogs: Vec<Dialog>,
    pub toasts: Vec<Toast>,
    pub transfers: Vec<Transfer>,
    pub status: Option<(String, Instant)>,
    pub previews: crate::preview::Previews,
    pub latex: crate::latex::Previews,
    last_session: String,
    session_at: Instant,
    was_focused: bool,
    /// Something happened since the session was written.
    session_dirty: bool,
    last_poll: Instant,
    last_activity: Instant,
    /// The same by the clock, which goes on while the computer sleeps.
    pub active_at: std::time::SystemTime,
    quitting: bool,
    pub font: String,
    /// How `panes` divide `pane_area`.
    pub split: Split,
    pub pane_area: Area,
    /// Tabs whose preview is visible, also while it slides out.
    pub previewed: Vec<u64>,
    pub hunk_popup: Option<(DocId, usize, egui::Pos2)>,
    pub drag: Option<crate::drag::Drag>,
    /// Commands chosen while the interface was being drawn.
    pub deferred: Vec<Cmd>,
    pub frame_start: Instant,
    /// Starts of Relay with `--wait` that have not returned yet.
    pub waiting: Vec<Waiting>,
    #[cfg(test)]
    pub on_ask: Option<Box<dyn Fn(Event)>>,
}

/// Each file with the tabs that show it, once there are any. The caller returns when this is dropped.
pub struct Waiting { files: Vec<(Location, Option<Vec<u64>>)>, forever: bool, _done: mpsc::Sender<()> }

pub fn window_size(d: &Dirs) -> [f32; 2] { persist::load_json::<Global>(&d.state.join("state.json")).0.window.unwrap_or([1200.0, 780.0]) }

impl App {
    pub fn new(ctx: egui::Context, dirs: Dirs, open: Vec<String>) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (t, c) = (tx.clone(), ctx.clone());
        let engine = Engine::new(dirs.clone(), Arc::new(move |e| { let _ = t.send(Msg::Engine(e)); c.request_repaint(); }))?;
        let (t, c) = (tx.clone(), ctx.clone());
        let highlighter = highlight::start(move |r| { let _ = t.send(Msg::Spans(r)); c.request_repaint(); });
        let (settings, w1) = persist::load_json::<Settings>(&dirs.config.join("settings.json"));
        let (global, _) = persist::load_json::<Global>(&dirs.state.join("state.json"));
        let store = Store::new(&dirs.config)?;
        let recovery = Arc::new(Recovery::new(&dirs.state)?);
        let history = Arc::new(History::new(&dirs.state, settings.history_versions.max(1), settings.history_days.max(1))?);
        let rescue = Rescue::new(&dirs.state)?;
        let h = history.clone();
        // At once and then daily, as Relay may run for weeks.
        std::thread::Builder::new().name("history".into()).spawn(move || loop { h.clean(); std::thread::sleep(Duration::from_secs(86400)); })?;
        let mut spaces = store.list();
        spaces.sort_by_key(|s| global.order.iter().position(|o| *o == s.0).unwrap_or(usize::MAX));
        let ws = store.load(&global.workspace).or_else(|| spaces.first().and_then(|w| store.load(&w.0)))
            .unwrap_or_else(|| Workspace { name: "Default".into(), ..Default::default() });
        if !spaces.iter().any(|s| s.0 == ws.id) { spaces.push((ws.id.clone(), ws.name.clone())); }
        let themes = Theme::all(&dirs.config.join("themes"));
        let theme = themes.iter().find(|t| t.name == settings.theme).unwrap_or(&themes[0]).clone();
        let (keymap, w2) = Keymap::new(&settings.keys);
        let now = Instant::now();
        let mut a = Self {
            ctx, engine, tx, rx, highlighter, settings, themes, theme, keymap, store, recovery, history, rescue, global, ws, rooms: HashMap::new(), spaces, rooms_changed: false,
            docs: BTreeMap::new(), panes: vec![Pane::default()], pane: 0, next_id: 1, untitled: 0, closed: vec![],
            opening: HashMap::new(), peek: None, queued: vec![], tree: Tree::default(), git: HashMap::new(), metrics: HashMap::new(),
            terms: vec![], term_active: 0, term_focus: false, web_focus: false, build: None, build_choice: HashMap::new(), palette: None,
            index: HashMap::new(), find: None, dialogs: vec![], toasts: vec![], transfers: vec![], status: None,
            previews: Default::default(), latex: Default::default(), last_session: String::new(), session_at: now, was_focused: true, session_dirty: true, last_poll: now,
            last_activity: now, active_at: std::time::SystemTime::now(), quitting: false, waiting: vec![], font: String::new(), split: Split::default(), pane_area: Area { x: 0.0, y: 0.0, w: 900.0, h: 700.0 }, previewed: vec![], hunk_popup: None, drag: None, deferred: vec![], frame_start: now,
            #[cfg(test)]
            on_ask: None,
        };
        a.apply_settings();
        for w in w1.into_iter().chain(w2) { a.error(w); }
        a.restore_layout(true);
        for (l, p) in a.rescue.left() { let d = a.describe(&l); a.error(format!("Relay ended while it was writing {d}. If that file is damaged, its previous content is in {}", p.display())); }
        for h in a.engine.hosts() {
            let wanted = a.ws.connected.contains(&MachineId(h.id.clone())) && a.settings.reconnect_at_startup;
            if h.connect_at_startup || wanted { a.connect(&MachineId(h.id)); }
        }
        a.open_args(open);
        Ok(a)
    }

    // ---- plumbing -------------------------------------------------------

    pub fn id(&mut self) -> u64 { self.next_id += 1; self.next_id }

    /// Runs `f` in the background, then `done` on the UI thread.
    pub fn task<T: Send + 'static>(&self, f: impl Future<Output = T> + Send + 'static, done: impl FnOnce(&mut App, T) + Send + 'static) {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.engine.rt.spawn(async move {
            let r = f.await;
            let _ = tx.send(Msg::Do(Box::new(move |a| done(a, r))));
            ctx.request_repaint();
        });
    }
    pub fn blocking<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(&mut App, T) + Send + 'static) {
        let j = self.engine.rt.spawn_blocking(f);
        self.task(j, move |a, r| if let Ok(r) = r { done(a, r) });
    }
    /// A sender for background work that reports repeatedly.
    pub fn poster(&self) -> impl Fn(Action) + Send + Sync + Clone + 'static {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        move |a| { let _ = tx.send(Msg::Do(a)); ctx.request_repaint(); }
    }
    pub fn error(&mut self, s: impl Into<String>) {
        let text = s.into();
        log::warn!("{text}");
        self.toasts.retain(|t| t.text != text);
        self.toasts.push(Toast { text, error: true, until: Instant::now() + Duration::from_secs(12) });
    }
    pub fn info(&mut self, s: impl Into<String>) {
        self.toasts.push(Toast { text: s.into(), error: false, until: Instant::now() + Duration::from_secs(5) });
    }
    pub fn note(&mut self, s: impl Into<String>) { self.status = Some((s.into(), Instant::now())); }

    pub fn apply_settings(&mut self) {
        self.show_theme(None);
        self.ctx.set_zoom_factor(self.settings.ui_scale.clamp(0.6, 3.0));
        self.engine.set_monitoring(if self.settings.monitoring { self.settings.monitor_interval_s.max(2) } else { 0 });
        let (k, errors) = Keymap::new(&self.settings.keys);
        self.keymap = k;
        for e in errors { self.error(e); }
        crate::fonts::load(self);
    }
    /// Shows a theme without choosing it, or the chosen one again.
    pub fn show_theme(&mut self, name: Option<&str>) {
        let name = name.unwrap_or(&self.settings.theme);
        self.theme = self.themes.iter().find(|t| t.name == name).unwrap_or(&self.themes[0]).clone();
        self.theme.apply(&self.ctx);
        crate::motion::apply(&self.ctx, self.settings.animations);
    }
    pub fn reload_themes(&mut self) { self.themes = Theme::all(&self.engine.dirs.config.join("themes")); }
    pub fn save_settings(&mut self) {
        if let Err(e) = persist::save_json(&self.engine.dirs.config.join("settings.json"), &self.settings) { self.error(format!("Cannot save settings: {e}")); }
    }

    // ---- queries --------------------------------------------------------

    pub fn tab(&self) -> Option<&Tab> { let p = &self.panes[self.pane]; p.tabs.get(p.active) }
    pub fn tab_mut(&mut self) -> Option<&mut Tab> { let p = &mut self.panes[self.pane]; p.tabs.get_mut(p.active) }
    pub fn doc_id(&self) -> Option<DocId> { self.tab()?.doc() }
    pub fn doc_id_in_focus(&self, tab: u64) -> bool { self.tab().is_some_and(|t| t.id == tab) }
    pub fn doc(&self) -> Option<&Doc> { self.docs.get(&self.doc_id()?) }
    pub fn doc_mut(&mut self) -> Option<&mut Doc> { let id = self.doc_id()?; self.docs.get_mut(&id) }
    pub fn tab_by_id(&mut self, id: u64) -> Option<&mut Tab> { self.all_tabs_mut().find(|t| t.id == id) }
    /// The file in the focused tab, edited or viewed.
    pub fn location(&self) -> Option<&Location> {
        match &self.tab()?.kind { TabKind::Doc(d) => self.docs.get(d)?.d.location.as_ref(), TabKind::View(v) => Some(&v.location), _ => None }
    }
    /// The focused document and its view.
    pub fn both(&mut self) -> Option<(&mut Doc, &mut View)> {
        let p = &mut self.panes[self.pane];
        let t = p.tabs.get_mut(p.active)?;
        Some((self.docs.get_mut(&t.doc()?)?, &mut t.view))
    }
    pub fn find_doc(&self, l: &Location) -> Option<DocId> {
        self.docs.iter().find(|d| d.1.d.location.as_ref() == Some(l)).map(|d| d.0).copied()
    }
    pub fn read_only(&self, l: &Location) -> bool {
        self.ws.is_read_only(l) || self.server_read_only(l)
    }
    pub fn server_read_only(&self, l: &Location) -> bool { !l.machine.is_local() && self.engine.host(&l.machine.0).is_some_and(|h| h.read_only) }
    /// The same for an open document. One that only a waiting workspace shows
    /// follows the marks of that workspace.
    fn doc_read_only(&self, id: DocId, l: &Location) -> bool {
        match self.elsewhere(|t| t.doc() == Some(id)) { Some(r) => self.rooms[&r].ws.is_read_only(l) || self.server_read_only(l), None => self.read_only(l) }
    }
    pub fn deny_doc(&mut self, id: DocId) -> bool {
        let Some(l) = self.docs.get(&id).and_then(|d| d.d.location.clone()) else { return false };
        let r = self.doc_read_only(id, &l);
        if r { self.error(format!("{}: {}", l.name(), FsError::ReadOnly)); }
        r
    }
    /// Renaming, moving or deleting changes everything inside as well.
    pub fn deny_whole(&mut self, l: &Location) -> bool {
        if self.deny_read_only(l) { return true; }
        let Some(i) = self.ws.read_only_inside(l) else { return false };
        self.error(format!("{} contains {}, which is marked read-only in Relay", l.name(), relay_core::path::relative(&i.path, &l.path)));
        true
    }
    pub fn set_read_only(&mut self, items: &[Location], on: bool) {
        for l in items { self.ws.set_read_only(l, on); }
        let waiting = on && self.docs.values().any(|d| d.d.dirty() && d.d.location.as_ref().is_some_and(|l| items.iter().any(|i| l.is_within(i))));
        if waiting { self.info("Changes that are not saved yet stay open. They can be saved once the file is writable again."); }
        self.save_session();
    }
    pub fn deny_read_only(&mut self, l: &Location) -> bool {
        let r = self.read_only(l);
        if r { self.error(format!("{}: {}", l.name(), FsError::ReadOnly)); }
        r
    }
    pub fn describe(&self, l: &Location) -> String {
        if l.machine.is_local() { l.path.clone() } else { format!("{} — {}", l.path, self.engine.title(&l.machine)) }
    }
    pub fn git_status(&self, l: &Location, dir: bool) -> Option<FileStatus> {
        self.repo(l)?.1.of(&l.path, dir)
    }
    pub fn repo(&self, l: &Location) -> Option<(&Location, &RepoStatus)> {
        self.git.iter().filter(|(r, _)| l.is_within(r)).max_by_key(|(r, _)| r.path.len())
    }

    // ---- connections ----------------------------------------------------

    fn needs_vault(&self, id: &str, depth: usize) -> bool {
        self.engine.host(id).is_some_and(|h| {
            matches!(h.auth, Auth::SavedPassword | Auth::Identity { .. }) || (depth < 8 && h.jump.iter().any(|j| self.needs_vault(j, depth + 1)))
        })
    }
    pub fn connect(&mut self, id: &MachineId) {
        if id.is_local() || self.engine.state(id).online() { return; }
        let locked = !self.engine.vault.lock().unwrap().unlocked();
        if self.needs_vault(&id.0, 0) && locked {
            let id = id.clone();
            self.with_vault(Box::new(move |a| a.engine.connect(&id)));
        } else {
            self.engine.connect(id);
        }
    }

    /// Locks the vault if nobody has used Relay for long, or tells when to look again.
    fn lock_if_idle(&mut self) -> Option<Duration> {
        let limit = Duration::from_secs(self.settings.autolock().checked_mul(60).filter(|l| *l > 0)?);
        // A worker is using it, which may take a moment.
        let Ok(open) = self.engine.vault.try_lock().map(|v| v.unlocked()) else { return Some(Duration::from_secs(1)) };
        if !open { return None; }
        let idle = self.last_activity.elapsed().max(self.active_at.elapsed().unwrap_or_default());
        if idle < limit { return Some(limit - idle + Duration::from_millis(100)); }
        self.lock_vault("Vault locked after a time without use");
        None
    }
    pub fn lock_vault(&mut self, why: &str) {
        self.engine.vault.lock().unwrap().lock();
        // This window holds a copy of what is being edited.
        self.dialogs.retain(|d| !matches!(d, Dialog::VaultManager(_)));
        self.note(why);
    }

    /// Runs `then` once the vault is unlocked, asking for the password if needed.
    pub fn with_vault(&mut self, then: Action) {
        let (exists, open) = { let v = self.engine.vault.lock().unwrap(); (v.exists(), v.unlocked()) };
        if open { return then(self); }
        // A pending unlock dialog serves every waiting action.
        if let Some(Dialog::Vault(v)) = self.dialogs.iter_mut().find(|d| matches!(d, Dialog::Vault(_))) { v.then.push(then); return; }
        self.dialogs.push(Dialog::Vault(crate::dialogs::VaultPrompt::new(!exists, then)));
        if exists && self.settings.vault_keychain {
            let v = self.engine.vault.clone();
            self.blocking(move || v.lock().unwrap().unlock_from_keychain(), |a, r| {
                if r.is_ok() { a.vault_opened(); }
            });
        }
    }
    pub fn vault_opened(&mut self) {
        let i = self.dialogs.iter().position(|d| matches!(d, Dialog::Vault(_)));
        if let Some(Dialog::Vault(v)) = i.map(|i| self.dialogs.remove(i)) { for f in v.then { f(self); } }
    }

    fn on_state(&mut self, id: MachineId, s: ConnState) {
        match &s {
            ConnState::Online => {
                for w in self.all_ws_mut().filter(|w| w.members.iter().any(|m| m.machine == id)) { w.connected.insert(id.clone()); }
                if let Some(h) = self.engine.host(&id.0) && let Some(s) = self.servers_ui() { s.learned(&h); }
                self.show_home_if_empty(&id);
                self.refresh_tree(Some(&id));
                crate::terminal_view::reattach(self, &id);
                if self.status.as_ref().is_some_and(|s| s.0.ends_with("Reconnecting…")) { self.status = None; }
                let (now, later) = std::mem::take(&mut self.queued).into_iter().partition(|q: &(Location, How)| q.0.machine == id);
                self.queued = later;
                self.open_all(now);
                let docs: Vec<DocId> = self.docs.iter().filter(|d| d.1.d.location.as_ref().is_some_and(|l| l.machine == id)).map(|d| *d.0).collect();
                self.check_visible_views();
                for d in docs { if self.is_placeholder(d) { self.fill_placeholder(d); } else { self.check(d, true); self.refresh_doc_git(d); } }
            }
            // Lost while the vault was locked: once it is open, go on.
            ConnState::Offline { error: Some(e) } if e.contains("vault is locked") && self.needs_vault(&id.0, 0) && self.engine.vault.try_lock().is_ok_and(|v| !v.unlocked()) => {
                self.metrics.remove(&id);
                self.connect(&id);
            }
            ConnState::Offline { error: Some(e) } => {
                let t = self.engine.title(&id);
                self.error(format!("{t}: {e}"));
                self.queued.retain(|q| q.0.machine != id);
                self.metrics.remove(&id);
            }
            ConnState::Offline { error: None } => { self.metrics.remove(&id); }
            ConnState::Retrying { error, .. } => { let m = format!("{}: {error}. Reconnecting…", self.engine.title(&id)); self.note(m); self.metrics.remove(&id); }
            ConnState::Connecting => {}
        }
    }

    // ---- opening --------------------------------------------------------

    fn open_args(&mut self, args: Vec<String>) {
        for a in args { self.open_arg(&a); }
    }

    /// Keeps `done` until every one of these files has been closed. Without
    /// one, or for a folder, that is when Relay ends.
    pub fn wait_for(&mut self, files: Vec<Option<Location>>, done: mpsc::Sender<()>) {
        let forever = files.is_empty() || files.iter().any(|f| f.is_none());
        self.waiting.push(Waiting { files: files.into_iter().flatten().map(|l| (l, None)).collect(), forever, _done: done });
    }
    fn end_waiting(&mut self) {
        let mut w = std::mem::take(&mut self.waiting);
        for x in &mut w {
            x.files.retain_mut(|(l, tabs)| {
                // By tab from then on, as a file may get another name.
                let now: Vec<u64> = self.all_tabs().filter(|t| match &t.kind {
                    TabKind::Doc(d) => self.docs.get(d).is_some_and(|d| d.d.location.as_ref() == Some(l)),
                    TabKind::View(v) => v.location == *l,
                    _ => false,
                }).map(|t| t.id).collect();
                if !now.is_empty() { *tabs = Some(now); return true; }
                tabs.as_ref().is_none_or(|ids| self.all_tabs().any(|t| ids.contains(&t.id)))
            });
        }
        w.retain(|x| x.forever || !x.files.is_empty());
        self.waiting = w;
    }
    /// A file that cannot be opened will not be closed either.
    fn not_opened(&mut self, l: &Location) { for w in &mut self.waiting { w.files.retain(|f| f.0 != *l || f.1.is_some()); } }

    /// Opens a path or `ssh://` URL given on the command line, and says which
    /// file that is unless it has to be asked for.
    pub fn open_arg(&mut self, arg: &str) -> Option<Location> {
        if let Some(rest) = arg.strip_prefix("ssh://") {
            let (auth, path) = rest.split_once('/').map_or((rest, String::new()), |(a, p)| (a, format!("/{p}")));
            let id = self.host_for(auth);
            self.connect(&id);
            let known = (!path.is_empty() && !path.starts_with("/~/")).then(|| Location::new(id.clone(), path.clone()));
            let engine = self.engine.clone();
            // The connection may need answers from the user; wait for it.
            self.task(async move {
                let m = engine.ssh(&id);
                let mut st = m.state.subscribe();
                let mut started = false;
                loop {
                    match st.borrow_and_update().clone() {
                        ConnState::Online => break,
                        ConnState::Offline { .. } if started => return None,
                        ConnState::Offline { .. } => {}
                        _ => started = true,
                    }
                    if st.changed().await.is_err() { return None; }
                }
                let m = engine.machine(&id);
                let path = if path.is_empty() { m.home().await.ok()? } else if let Some(p) = path.strip_prefix("/~/") {
                    relay_core::path::join(&m.home().await.ok()?, p)
                } else { path };
                let kind = m.stat(&path).await;
                Some((Location::new(id, path), kind))
            }, |a, r| if let Some((l, kind)) = r { a.open_any(l, None, kind) });
            return known;
        }
        let (path, line) = match arg.rsplit_once(':') {
            Some((p, l)) if !std::path::Path::new(arg).exists() && l.parse::<usize>().is_ok() => (p, l.parse::<usize>().ok()),
            _ => (arg, None),
        };
        let p = std::path::absolute(path).unwrap_or_else(|_| path.into());
        let l = Location::local(relay_core::path::normalize(&relay_core::path::from_native(&p)));
        let m = self.engine.machine(&l.machine);
        let (l2, known) = (l.clone(), l.clone());
        self.task(async move { m.stat(&l2.path).await }, move |a, k| a.open_any(l, line.map(|n| n.saturating_sub(1)), k));
        Some(known)
    }

    fn open_any(&mut self, l: Location, line: Option<usize>, stat: relay_core::FsResult<relay_core::machine::Stat>) {
        let dir = matches!(&stat, Ok(s) if s.kind == relay_core::machine::Kind::Dir);
        if !dir && !l.machine.is_local() { self.join(&l.machine); }
        match stat {
            Ok(_) if dir => self.add_root(l),
            Ok(_) => self.open_with(l, How { line, ..Default::default() }),
            Err(FsError::NotFound) => { let id = self.add_doc(Document::for_new_file(l)); self.show_doc(id); }
            Err(e) => { self.not_opened(&l); let d = self.describe(&l); self.error(format!("{d}: {e}")); }
        }
    }

    /// Finds the profile for `[user@]host[:port]`, creating one if necessary.
    fn host_for(&mut self, auth: &str) -> MachineId {
        let (user, rest) = auth.rsplit_once('@').unwrap_or(("", auth));
        let (host, port) = rest.rsplit_once(':').and_then(|(h, p)| Some((h, p.parse::<u16>().ok()?))).unwrap_or((rest, 0));
        let matches = |h: &HostProfile| (h.name.eq_ignore_ascii_case(host) || h.host.eq_ignore_ascii_case(host))
            && (user.is_empty() || h.user == user) && (port == 0 || h.port == port);
        if let Some(h) = self.engine.hosts().into_iter().find(matches) { return MachineId(h.id); }
        let home = dirs_home();
        let imported = relay_core::ssh_config::import(&home.join(".ssh/config"), &home);
        let p = if let Some(h) = imported.iter().find(|h| matches(h)) {
            for j in imported.iter().filter(|j| h.jump.contains(&j.id)) { let _ = self.engine.put_host(j.clone()); }
            h.clone()
        } else {
            HostProfile { name: rest.into(), host: host.into(), user: user.into(), port: if port == 0 { 22 } else { port }, ..Default::default() }
        };
        let id = MachineId(p.id.clone());
        if let Err(e) = self.engine.put_host(p) { self.error(e.to_string()); }
        id
    }

    pub fn open(&mut self, l: Location) { self.open_at(l, None); }

    pub fn open_at(&mut self, l: Location, line: Option<usize>) { self.open_with(l, How { line, ..Default::default() }); }
    pub fn open_with(&mut self, l: Location, how: How) { self.open_all(vec![(l, how)]); }
    /// Opens files in the focused pane, each in a tab of its own.
    pub fn open_here(&mut self, l: Vec<Location>) { self.open_all(l.into_iter().map(|l| (l, How { here: true, ..Default::default() })).collect()); }

    /// Opens files together, so that their tabs keep the given order.
    fn open_all(&mut self, list: Vec<(Location, How)>) {
        let mut load = Vec::new();
        for (l, mut how) in list {
            self.peek = how.temporary.then(|| l.clone());
            how.pane = how.pane.or(Some(self.panes[self.pane].id));
            if self.find_doc(&l).is_some() || self.is_viewed(&l) { load.push((l, how, false)); continue; }
            if !self.engine.state(&l.machine).online() {
                let id = l.machine.clone();
                let n = format!("Connecting to {}…", self.engine.title(&id));
                self.note(n);
                match self.queued.iter_mut().find(|q| q.0 == l) { Some(q) => { how.temporary &= q.1.temporary; q.1 = how; } None => self.queued.push((l, how)) }
                self.connect(&id);
                continue;
            }
            // The second click of a double click arrives while the file is loading.
            if let Some(h) = self.opening.get_mut(&l) { how.temporary &= h.temporary; how.line = how.line.or(h.line); *h = how; continue; }
            self.opening.insert(l.clone(), how);
            load.push((l, how, true));
        }
        if load.iter().all(|l| !l.2) { for (l, how, _) in load { self.show_open(&l, how); } return; }
        let n = match &load[..] { [(l, ..)] => format!("Opening {}…", l.name()), v => format!("Opening {} files…", v.len()) };
        self.note(n);
        let jobs: Vec<_> = load.into_iter().map(|(l, how, needed)| (self.engine.machine(&l.machine), if viewer::by_name(&l.path).is_some() { viewer::MAX_FILE } else { self.settings.max_file_mb << 20 }, l, how, needed)).collect();
        self.task(async move {
            futures::future::join_all(jobs.into_iter().map(|(m, limit, l, how, needed)| async move { let r = if needed { Some(sync::load(&*m, &l.path, limit).await) } else { None }; (l, how, r) })).await
        }, |a, done| {
            a.status = None;
            for (l, how, r) in done { match r { Some(r) => a.loaded(l, r), None => a.show_open(&l, how) } }
        });
    }
    /// The waiting workspace in which a file was opened, if it is not the visible one.
    fn room_for(&self, how: &How) -> Option<String> { self.rooms.values().find(|r| r.panes.iter().any(|p| Some(p.id) == how.pane)).map(|r| r.ws.id.clone()) }
    fn loaded(&mut self, l: Location, r: relay_core::FsResult<sync::Loaded>) {
        let how = self.opening.get(&l).copied().unwrap_or_default();
        if let Some(w) = self.room_for(&how) { return self.inside(&w, |a| a.loaded(l, r)); }
        self.opening.remove(&l);
        // Something else was looked at in the meantime.
        if how.temporary && self.peek.as_ref() != Some(&l) { return; }
        if self.find_doc(&l).is_some() || self.is_viewed(&l) { return self.show_open(&l, how); }
        let r = r.map_err(|e| e.to_string());
        if let Some(kind) = viewer::by_name(&l.path).or_else(|| r.as_ref().ok().and_then(|x| viewer::by_content(&x.data))) && r.is_ok() {
            let t = self.viewer_tab(l.clone(), kind, r.ok(), 0.0);
            if !how.temporary { self.remember(&l); }
            return self.place(t, how);
        }
        match r.and_then(|x| Document::from_loaded(l.clone(), x, None).map_err(|e| e.to_string())) {
            Ok(d) => { self.add_doc(d); self.show_open(&l, how); }
            Err(e) => { self.not_opened(&l); let d = self.describe(&l); self.error(format!("Cannot open {d}: {e}")); }
        }
    }
    /// Shows a file that has been loaded.
    fn show_open(&mut self, l: &Location, how: How) {
        if let Some(w) = self.room_for(&how) { return self.inside(&w, |a| a.show_open(l, how)); }
        if !how.temporary { self.remember(l); }
        match self.find_doc(l) {
            Some(id) => self.place_doc(id, how),
            None => if !self.show_tab(|t| t.shows(l), how) && let Some(t) = self.viewer_copy(l) { self.place(t, how) },
        }
        if let Some(n) = how.line { self.goto_line(n); }
    }
    fn remember(&mut self, l: &Location) {
        self.global.recent.retain(|r| r != l);
        self.global.recent.insert(0, l.clone());
        self.global.recent.truncate(20);
    }
    /// Whether the user has allowed `kind` for this place, including all of `what`.
    pub fn trusts(&self, kind: &str, place: &Location, what: &[String]) -> bool {
        self.global.trust.iter().any(|t| t.kind == kind && t.place == *place && what.iter().all(|w| t.what.contains(w)))
    }
    pub fn trust(&mut self, kind: &str, place: Location, what: Vec<String>) {
        self.global.trust.retain(|t| t.kind != kind || t.place != place);
        self.global.trust.push(Trust { kind: kind.into(), place, what });
        self.save_global();
    }
    /// Whether an earlier consent for this place covers something else now.
    pub fn trusted_before(&self, kind: &str, place: &Location) -> bool { self.global.trust.iter().any(|t| t.kind == kind && t.place == *place) }
    pub fn trusts_any(&self) -> bool { !self.global.trust.is_empty() || self.all_terms().any(|t| t.trusted()) || self.latex.trusts_any() }
    pub fn trust_nothing(&mut self) {
        self.global.trust.clear();
        self.save_global();
        // What is open goes by the new state too.
        self.previews.web.clear();
        for t in self.all_terms_mut() { t.distrust(); }
        self.latex.distrust(None);
    }
    /// The same for one machine, whose place another may have taken.
    pub fn distrust(&mut self, m: &MachineId) {
        self.global.trust.retain(|t| t.place.machine != *m);
        self.save_global();
        for t in self.all_terms_mut().filter(|t| t.machine == *m) { t.distrust(); }
        self.latex.distrust(Some(m));
        let gone: Vec<u64> = self.all_tabs().filter(|t| t.doc().and_then(|d| self.docs.get(&d)?.d.location.as_ref()).is_some_and(|l| l.machine == *m)).map(|t| t.id).collect();
        for t in gone { self.previews.web.remove(&t); }
    }
    pub fn recent(&self) -> &[Location] { &self.global.recent }

    pub fn add_doc(&mut self, mut d: Document) -> DocId {
        let id = self.id();
        if !self.settings.detect_indentation || !d.buffer.indent_found {
            d.buffer.indent = relay_core::buffer::Indent { width: self.settings.tab_width.clamp(1, 16), tabs: self.settings.use_tabs };
        }
        let n = d.buffer.lines();
        let old = Instant::now() - Duration::from_secs(1);
        self.docs.insert(id, Doc {
            d, spans: vec![Arc::from([]); n], spans_gen: 0, git_base: None, hunks: vec![], changed_at: None, hunks_stale: false,
            recover: false, has_recovery: false, checked: old, waiting: false, restore_cursor: 0, checking: false, resave: false, after_save: vec![], discarded: false, unkept: false, merge: None, postponed: None,
        });
        self.highlight(id, 0);
        self.refresh_doc_git(id);
        id
    }

    fn highlight(&mut self, id: DocId, from: usize) {
        let Some(d) = self.docs.get(&id) else { return };
        let _ = self.highlighter.send(highlight::Msg::Highlight(highlight::Request {
            doc: id, version: d.d.buffer.version, text: d.d.buffer.rope().clone(), syntax: d.d.syntax.clone(), from, until: 0,
        }));
    }
    pub fn set_syntax(&mut self, id: DocId, name: &str) {
        let Some(d) = self.docs.get_mut(&id) else { return };
        d.d.syntax = name.into();
        d.spans = vec![Arc::from([]); d.d.buffer.lines()];
        d.spans_gen += 1;
        self.highlight(id, 0);
    }

    pub fn new_tab(&mut self, kind: TabKind) -> Tab {
        let mut view = View::default();
        view.want_focus = true;
        Tab { id: self.id(), kind, view, preview: false, temporary: false }
    }
    pub fn push_tab(&mut self, t: Tab) {
        let p = &mut self.panes[self.pane];
        let at = if p.tabs.is_empty() { 0 } else { p.active + 1 };
        p.tabs.insert(at, t);
        p.active = at;
        self.on_tab_shown();
    }
    /// Activates the tab showing a document, or creates one.
    pub fn show_doc(&mut self, id: DocId) { self.place_doc(id, How::default()); }
    fn place_doc(&mut self, id: DocId, how: How) {
        if !self.show_tab(|t| t.doc() == Some(id), how) { let t = self.new_tab(TabKind::Doc(id)); self.place(t, how); }
    }
    /// Activates an existing tab; answers whether there is one.
    fn show_tab(&mut self, is: impl Fn(&Tab) -> bool, how: How) -> bool {
        if let Some(p) = how.pane.and_then(|id| self.panes.iter().position(|p| p.id == id)) { self.pane = p; }
        let here = self.panes[self.pane].tabs.iter().position(&is).map(|i| (self.pane, i));
        let found = here.or_else(|| self.panes.iter().enumerate().filter(|_| !how.here).find_map(|(p, x)| Some((p, x.tabs.iter().position(&is)?))));
        let Some((p, i)) = found else { return false };
        self.pane = p;
        self.panes[p].active = i;
        let t = &mut self.panes[p].tabs[i];
        t.view.want_focus = true;
        t.temporary &= how.temporary;
        self.on_tab_shown();
        true
    }
    /// Adds a tab, in place of the pane's temporary one if it is temporary too.
    fn place(&mut self, mut t: Tab, how: How) {
        if let Some(p) = how.pane.and_then(|id| self.panes.iter().position(|p| p.id == id)) { self.pane = p; }
        t.temporary = how.temporary;
        let old = self.panes[self.pane].tabs.iter().position(|t| t.temporary).filter(|_| how.temporary);
        let Some(i) = old else { return self.push_tab(t) };
        let (gone, p) = (self.panes[self.pane].tabs[i].id, &mut self.panes[self.pane]);
        p.tabs.insert(i + 1, t);
        p.active = i + 1;
        // Nothing unsaved is ever replaced.
        let busy = p.tabs[i].doc().and_then(|d| self.docs.get(&d)).is_some_and(|d| d.d.dirty() || d.d.saving || d.merge.is_some());
        if busy { p.tabs[i].temporary = false; self.on_tab_shown(); } else { self.drop_tab(gone); }
    }
    /// Turns the temporary tabs of a document into ordinary ones.
    pub fn keep_doc(&mut self, id: DocId) {
        let mut kept = false;
        for t in self.all_tabs_mut().filter(|t| t.temporary && t.doc() == Some(id)) { t.temporary = false; kept = true; }
        if kept && let Some(l) = self.docs.get(&id).and_then(|d| d.d.location.clone()) { self.remember(&l); }
    }
    pub fn on_tab_shown(&mut self) {
        self.tree.reveal = self.location().cloned();
        if let Some(l) = self.tree.reveal.clone() { self.expand_to(&l); }
        if let Some(id) = self.doc_id() { self.check(id, false); }
        if let Some(id) = self.tab().filter(|t| t.viewer().is_some()).map(|t| t.id) { self.check_view(id); }
        if let Some(f) = &mut self.find { f.stale = true; }
    }
    pub fn new_file(&mut self) {
        self.untitled += 1;
        let mut d = Document::untitled(self.untitled);
        d.format.encoding = self.settings.default_encoding.clone();
        let id = self.add_doc(d);
        let t = self.new_tab(TabKind::Doc(id));
        self.push_tab(t);
    }
    pub fn goto_line(&mut self, line: usize) {
        if let Some((d, v)) = self.both() {
            let l = line.min(d.d.buffer.lines() - 1);
            let p = d.d.buffer.line_start(l) + d.d.buffer.leading_ws(l);
            d.d.buffer.set_sels(vec![relay_core::buffer::Sel::caret(p)]);
            v.reveal = Some(true);
            v.want_focus = true;
        }
    }

    // ---- saving ---------------------------------------------------------

    /// Whether earlier versions and unsaved text of this file may be kept on this computer.
    pub fn may_copy(&self, l: &Location) -> bool { l.machine.is_local() || !self.engine.host(&l.machine.0).is_some_and(|h| h.no_copies) }
    /// The local history, if this file has one.
    pub fn history_of(&self, l: &Location) -> Option<Arc<History>> { (self.settings.local_history && self.may_copy(l)).then(|| self.history.clone()) }
    pub fn keep(&self, l: &Location, strict: bool) -> Keep { Keep { location: l.clone(), history: self.history_of(l), strict, rescue: self.rescue.clone() } }
    /// Tells about saves that did not go as usual.
    pub fn tell(&mut self) { for n in self.rescue.notices() { self.error(n); } }

    pub fn save(&mut self, id: DocId) {
        // Whatever waits for this save waits for no other, unless it starts.
        let then = self.docs.get_mut(&id).map(|d| std::mem::take(&mut d.after_save)).unwrap_or_default();
        self.save_then(id, then);
    }
    fn save_then(&mut self, id: DocId, then: Vec<Action>) {
        self.keep_doc(id);
        let Some(d) = self.docs.get(&id) else { return };
        let moving = d.d.location.clone().is_some_and(|l| self.is_moving(&l));
        let d = self.docs.get_mut(&id).unwrap();
        if d.d.saving || moving { d.resave = true; d.after_save.extend(then); return; }
        if d.merge.is_some() { return self.info("Resolve or postpone the merge first."); }
        if d.d.conflict.is_some() { return self.open_merge(id); }
        if d.d.location.is_none() { return self.save_as_then(id, then); }
        if self.deny_doc(id) { return; }
        let (trim, eof) = (self.settings.trim_on_save, self.settings.final_newline);
        let d = self.docs.get_mut(&id).unwrap();
        tidy(&mut d.d.buffer, trim, eof);
        if let Some(j) = d.d.save() { d.after_save = then; self.run_save(id, j, false); }
    }

    /// `strict`: only if the version being replaced can be kept.
    pub fn run_save(&mut self, id: DocId, j: SaveJob, strict: bool) {
        let (m, keep) = (self.engine.machine(&j.location.machine), self.keep(&j.location, strict));
        self.task(async move {
            let k = j.clone();
            let r = match tokio_blocking(move || k.data()).await {
                Some(Ok(data)) => {
                    let r = sync::save(&*m, &j.location.path, j.expect.clone(), &data, Some(&keep)).await;
                    if matches!(r, Ok(sync::Saved::Ok(_))) && let Some(h) = keep.history.clone() {
                        let l = j.location.clone();
                        let _ = tokio_blocking(move || h.record(&l, &data, "saved")).await;
                    }
                    r
                }
                Some(Err(e)) => Err(FsError::Other(e.to_string())),
                None => Err(FsError::Other("the text could not be prepared".into())),
            };
            (j, r)
        }, move |a, (j, r)| a.saved(id, j, r));
    }

    fn saved(&mut self, id: DocId, j: SaveJob, r: relay_core::FsResult<sync::Saved>) {
        self.tell();
        let Some(d) = self.docs.get_mut(&id) else { return };
        let (l, new_place) = (j.location.clone(), d.d.location.as_ref() != Some(&j.location));
        let old_syntax = d.d.syntax.clone();
        let o = d.d.finish_save(j, r);
        d.recover = true;
        d.changed_at = Some(Instant::now() - Duration::from_secs(5));
        let (resave, then) = (std::mem::take(&mut d.resave), std::mem::take(&mut d.after_save));
        let title = self.engine.title(&l.machine);
        match o {
            Outcome::Saved => {
                self.note(format!("Saved {}", self.describe(&l)));
                if new_place {
                    // A merge was about the file it has left.
                    let d = self.docs.get_mut(&id).unwrap();
                    (d.merge, d.postponed) = (None, None);
                    if d_syntax(self, id) != old_syntax { let s = d_syntax(self, id); self.set_syntax(id, &s); }
                    if let Some(p) = l.parent() { self.refresh_dir(p); }
                    self.on_tab_shown();
                }
                self.refresh_doc_git(id);
                self.refresh_repo_of(&l);
                self.previews.invalidate();
                self.latex.invalidate();
                // What was typed meanwhile is not saved yet.
                if self.docs[&id].d.dirty() { if resave || !then.is_empty() { self.save_then(id, then); } return; }
                for f in then { f(self); }
            }
            Outcome::Deferred => {
                // The newest text is the one to be saved later.
                if resave && self.docs[&id].d.buffer.modified() { return self.save(id); }
                self.info(format!("{title} is unreachable. {} is kept safely here and will be saved after reconnecting.", l.name()));
            }
            Outcome::Conflict => { self.info(format!("{} was changed on {title} in the meantime.", l.name())); self.open_merge(id); }
            Outcome::Missing => self.ask_recreate(id, &l, then),
            Outcome::Exists => {
                let kept = if self.history_of(&l).is_some() { "Its present content stays in local history." } else { "Its present content will be lost." };
                let text = format!("{} already exists. Replace it? {kept}", self.describe(&l));
                self.confirm("Replace file?", text, "Replace", move |a| a.save_over(id, l, then));
            }
            Outcome::Vacant => self.save_to(id, l, then),
            Outcome::Failed(e) => { let d = self.describe(&l); self.error(format!("Could not save {d}: {e}")); }
        }
    }

    fn ask_recreate(&mut self, id: DocId, l: &Location, then: Vec<Action>) {
        let text = format!("{} was deleted or moved on {}. Your text is still open here.", l.name(), self.engine.title(&l.machine));
        self.confirm("File no longer exists", text, "Create It Again", move |a| a.save_then(id, then));
    }

    pub fn save_as(&mut self, id: DocId) { self.save_as_then(id, vec![]); }
    fn save_as_then(&mut self, id: DocId, then: Vec<Action>) {
        let Some(d) = self.docs.get(&id) else { return };
        let (dir, name) = match &d.d.location {
            Some(l) => (l.parent(), l.name().to_owned()),
            None => (None, format!("{}.txt", d.d.title)),
        };
        let dir = dir.or_else(|| self.ws.roots().next());
        self.dialogs.push(Dialog::Browse(crate::dialogs::Browse::new(crate::dialogs::Purpose::Save(name), dir, Box::new(move |a, l| a.save_to(id, l, then)))));
        self.browse_refresh();
    }
    pub fn save_to(&mut self, id: DocId, l: Location, then: Vec<Action>) {
        if self.deny_read_only(&l) { return; }
        let Some(d) = self.docs.get_mut(&id) else { return };
        if d.d.location.as_ref() == Some(&l) { return self.save_then(id, then); }
        if d.d.saving { return self.info("The file is still being saved. Try again in a moment."); }
        let j = d.d.save_as(l, None);
        d.after_save = then;
        self.run_save(id, j, false);
    }
    /// Replaces an existing file the user agreed to overwrite: the one that is
    /// there now, and only if it can be kept in the history.
    fn save_over(&mut self, id: DocId, l: Location, then: Vec<Action>) {
        let (m, p, limit) = (self.engine.machine(&l.machine), l.path.clone(), self.settings.max_file_mb << 20);
        self.task(async move {
            let stat = m.stat(&p).await?;
            let (hash, size) = sync::digest(&*m, &p, limit).await?;
            Ok::<_, FsError>(sync::Base { hash, stat: relay_core::machine::Stat { size, ..stat } })
        }, move |a, r| {
            let b = match r { Ok(b) => Some(b), Err(FsError::NotFound) => None, Err(e) => { let d = a.describe(&l); return a.error(format!("{d} was not replaced: {e}")); } };
            let Some(d) = a.docs.get_mut(&id) else { return };
            if d.d.saving { return a.info("The file is still being saved. Try again in a moment."); }
            let j = d.d.save_as(l, b);
            d.after_save = then;
            a.run_save(id, j, true);
        });
    }
    /// Runs `f` once the document is saved completely. If that fails or is
    /// refused, it is forgotten.
    pub fn after_save(&mut self, id: DocId, f: Action) {
        let Some(d) = self.docs.get(&id) else { return };
        if d.d.dirty() || d.d.saving { self.docs.get_mut(&id).unwrap().after_save.push(f); self.save(id); } else { f(self); }
    }

    /// Compares a document with its file. Without `force`, only when the file
    /// looks different and not more than once a second.
    pub fn check(&mut self, id: DocId, force: bool) {
        let Some(d) = self.docs.get_mut(&id) else { return };
        let Some(l) = d.d.location.clone() else { return };
        if self.is_moving(&l) { return; }
        let d = self.docs.get_mut(&id).unwrap();
        if d.checking || d.d.saving || (!force && d.checked.elapsed() < Duration::from_secs(1)) || !self.engine.state(&l.machine).online() { return; }
        d.checking = true;
        d.checked = Instant::now();
        let known = d.d.base.as_ref().map(|b| (b.stat.mtime, b.stat.size));
        let (m, limit) = (self.engine.machine(&l.machine), self.settings.max_file_mb << 20);
        let place = l.clone();
        self.task(async move {
            if !force && let Ok(s) = m.stat(&l.path).await && Some((s.mtime, s.size)) == known { return None; }
            Some(sync::load(&*m, &l.path, limit).await)
        }, move |a, r| {
            let Some(d) = a.docs.get_mut(&id) else { return };
            d.checking = false;
            // The file may have been moved since.
            if d.d.location.as_ref() != Some(&place) || a.is_moving(&place) { return; }
            let d = a.docs.get_mut(&id).unwrap();
            let Some(r) = r else { return };
            // Content that arrives for the first time is not a change.
            let (was_dirty, first) = (d.d.dirty(), d.d.base.is_none());
            let name = d.d.title.clone();
            match d.d.reconcile(r) {
                Reconcile::Unchanged => if was_dirty && !d.d.dirty() { d.recover = true; d.changed_at = Some(Instant::now()); },
                Reconcile::Save(j) => { a.note(format!("Saving {name}…")); a.run_save(id, *j, false); }
                Reconcile::Refreshed => { if !first { a.note(format!("{name} changed on disk and was reloaded")); } a.sync_doc(id); a.refresh_doc_git(id); a.previews.invalidate(); a.latex.invalidate(); }
                Reconcile::Conflict => a.open_merge(id),
                Reconcile::Missing => if let Some(l) = a.docs[&id].d.location.clone() { a.ask_recreate(id, &l, vec![]) },
            }
        });
    }

    pub fn check_visible_views(&mut self) {
        let v: Vec<u64> = self.panes.iter().filter_map(|p| p.tabs.get(p.active).filter(|t| t.viewer().is_some()).map(|t| t.id)).collect();
        for id in v { self.check_view(id); }
    }

    pub fn open_merge(&mut self, id: DocId) {
        let Some(d) = self.docs.get_mut(&id) else { return };
        let Some(c) = &d.d.conflict else { return };
        if d.merge.is_none() {
            // Continue an earlier merge only if neither side has moved since.
            let old = d.postponed.take().filter(|m| m.is_for(&d.d.buffer.text(), &c.remote_text));
            d.merge = Some(old.unwrap_or_else(|| MergeUi::new(&d.d.base_text.to_string(), &d.d.buffer.text(), &c.remote_text, &d.d.syntax)));
        }
        if let Some(w) = self.elsewhere(|t| t.doc() == Some(id)) {
            let (n, name) = (self.docs[&id].d.title.clone(), self.rooms[&w].ws.name.clone());
            self.info(format!("{n} was changed on both sides. The versions are open for merging in the workspace “{name}”."));
            return self.inside(&w, |a| a.show_doc(id));
        }
        self.show_doc(id);
    }
    pub fn finish_merge(&mut self, id: DocId) {
        let Some(l) = self.docs.get(&id).and_then(|d| d.d.location.clone()) else { return };
        if self.deny_read_only(&l) { return; }
        self.with_both(id, |a, id| {
            let Some(d) = a.docs.get_mut(&id) else { return };
            let Some(m) = d.merge.take() else { return };
            let j = d.d.resolve(&m.result.text());
            a.sync_doc(id);
            if let Some(j) = j { a.run_save(id, j, false); }
        });
    }
    /// Puts both sides of a conflict into local history, whatever was chosen,
    /// and only then goes on; unless one of them has changed meanwhile.
    pub fn with_both(&mut self, id: DocId, then: impl FnOnce(&mut App, DocId) + Send + 'static) {
        let Some(d) = self.docs.get(&id) else { return };
        let (Some(c), Some(l)) = (&d.d.conflict, d.d.location.clone()) else { return };
        let Some(h) = self.history_of(&l) else { return then(self, id) };
        let (text, remote, f, seen) = (d.d.buffer.rope().clone(), c.remote_text.clone(), d.d.format.clone(), (d.d.buffer.version, c.remote.hash));
        self.blocking(move || {
            for (n, b) in [("local", text::encode_rope(&text, &f)), ("remote", text::encode(&remote, &f))] { h.record(&l, &b.map_err(|e| e.to_string())?, n).map_err(|e| e.to_string())?; }
            Ok::<_, String>(())
        }, move |a, r| {
            if let Err(e) = r { return a.error(format!("Both versions could not be kept in local history, so nothing was changed: {e}")); }
            if a.docs.get(&id).is_some_and(|d| d.d.conflict.as_ref().is_some_and(|c| (d.d.buffer.version, &c.remote.hash) == (seen.0, &seen.1))) { then(a, id); }
            else { a.info("One of the versions has changed meanwhile. Please look again."); }
        });
    }

    // ---- closing --------------------------------------------------------

    pub fn close_tab(&mut self, pane: usize, i: usize) {
        let Some(t) = self.panes.get(pane).and_then(|p| p.tabs.get(i)) else { return };
        let tab = t.id;
        let Some(id) = t.doc() else { return self.drop_tab(tab) };
        let shared = self.all_tabs().filter(|t| t.doc() == Some(id)).count() > 1;
        let d = &self.docs[&id];
        let empty_untitled = d.d.location.is_none() && d.d.buffer.is_empty();
        if shared || empty_untitled { return self.drop_tab(tab); }
        // Undone while it was being saved: the file would be left with the other text.
        if !d.d.dirty() { return if d.d.saving { self.after_save(id, Box::new(move |a| a.drop_tab(tab))) } else { self.drop_tab(tab) }; }
        let text = if d.d.pending.is_some() {
            format!("{} has a save waiting for its server. Closing it discards that save and your changes.", d.d.title)
        } else { format!("Save changes to {} before closing?", d.d.title) };
        self.dialogs.push(Dialog::Confirm {
            title: "Unsaved changes".into(), text,
            buttons: vec![
                ("Save".into(), Box::new(move |a: &mut App| a.after_save(id, Box::new(move |a| a.drop_tab(tab))))),
                ("Discard".into(), Box::new(move |a: &mut App| {
                    let Some(d) = a.docs.get_mut(&id) else { return };
                    d.discarded = true;
                    let (l, t, f) = (d.d.location.clone(), d.d.buffer.rope().clone(), d.d.format.clone());
                    if let Some((l, h)) = l.and_then(|l| a.history_of(&l).map(|h| (l, h))) {
                        a.blocking(move || text::encode_rope(&t, &f).map(|b| h.record(&l, &b, "discarded")), |a, r| if let Ok(Err(e)) = r { a.error(format!("The discarded text could not be kept in local history: {e}")); });
                    }
                    a.drop_tab(tab);
                })),
            ],
        });
    }

    pub fn drop_tab(&mut self, tab: u64) {
        if let Some(w) = self.elsewhere(|t| t.id == tab) { return self.inside(&w, |a| a.drop_tab(tab)); }
        let Some((p, i)) = self.panes.iter().enumerate().find_map(|(p, x)| Some((p, x.tabs.iter().position(|t| t.id == tab)?))) else { return };
        let t = self.panes[p].tabs.remove(i);
        let pane = &mut self.panes[p];
        if pane.active > i || pane.active >= pane.tabs.len() { pane.active = pane.active.saturating_sub(1); }
        if let Some(t) = pane.tabs.get_mut(pane.active) { t.view.want_focus = true; }
        if let Some(v) = t.viewer().filter(|_| !t.temporary) { self.closed.push(v.location.clone()); }
        if let Some(id) = t.doc() && !self.all_tabs().any(|t| t.doc() == Some(id)) {
            if let Some(l) = self.docs.get(&id).and_then(|d| d.d.location.clone()).filter(|_| !t.temporary) { self.closed.push(l); }
            self.forget_doc(id);
        }
        if self.panes[p].tabs.is_empty() { self.remove_pane(p); }
        self.on_tab_shown();
    }

    /// Lets go of a document that no tab shows. Changes that the user has not
    /// given up stay on this computer and are offered at the next start.
    pub fn forget_doc(&mut self, id: DocId) {
        if let Some(d) = self.docs.remove(&id) {
            let (r, ticket) = (self.recovery.clone(), self.recovery.ticket());
            if worth_keeping(&d) && !d.discarded && d.d.location.as_ref().is_none_or(|l| self.may_copy(l)) {
                if let Err(e) = r.store(ticket, &d.d.snapshot()) { self.error(format!("The unsaved text of {} could not be kept: {e}", d.d.title)); }
            } else {
                r.leave(&d.d.key);
                self.engine.rt.spawn_blocking(move || if let Err(e) = r.clear(ticket, &d.d.key) { log::warn!("cannot remove recovery data: {e}"); });
            }
        }
        let _ = self.highlighter.send(highlight::Msg::Forget(id));
    }

    /// Looks again at what is kept of the files of a server.
    pub fn recheck_copies(&mut self, m: &MachineId) {
        for d in self.docs.values_mut().filter(|d| d.d.location.as_ref().is_some_and(|l| l.machine == *m)) { d.recover = true; d.changed_at.get_or_insert(Instant::now()); }
    }

    // ---- sessions -------------------------------------------------------

    pub fn capture_layout(&mut self) {
        self.ws.layout.panes = self.panes.iter().map(|p| {
            let keep: Vec<(usize, TabState)> = p.tabs.iter().enumerate().filter_map(|(i, t)| {
                if let Some(v) = t.viewer() {
                    return Some((i, TabState { key: String::new(), location: Some(v.location.clone()), cursor: 0, scroll_line: v.position() as usize, preview: false, temporary: t.temporary, view: true }));
                }
                let d = self.docs.get(&t.doc()?)?;
                (d.d.location.is_some() || !d.d.buffer.is_empty()).then(|| (i, TabState {
                    key: d.d.key.clone(), location: d.d.location.clone(), cursor: if d.d.base.is_none() && d.d.buffer.is_empty() { d.restore_cursor } else { d.d.buffer.main().head }, scroll_line: t.view.scroll.y as usize, preview: t.preview, temporary: t.temporary, view: false,
                }))
            }).collect();
            PaneState { active: keep.iter().position(|k| k.0 >= p.active).unwrap_or(keep.len().saturating_sub(1)), tabs: keep.into_iter().map(|k| k.1).collect() }
        }).collect();
        (self.ws.layout.active_pane, self.ws.layout.split) = (self.pane, Some(self.split.clone()));
    }
    pub fn save_session(&mut self) {
        self.session_at = Instant::now();
        self.session_dirty = false;
        self.capture_layout();
        if self.rooms_changed { self.save_rooms(); }
        let s = serde_json::to_string(&self.ws).unwrap_or_default();
        self.global.window = self.ctx.input(|i| i.viewport().inner_rect).map(|r| [r.width(), r.height()]).or(self.global.window);
        if s != self.last_session {
            if let Err(e) = self.store.save(&self.ws) { log::warn!("cannot save workspace: {e}"); }
            self.save_global();
            self.last_session = s;
        }
    }
    pub fn save_global(&mut self) {
        self.global.workspace = self.ws.id.clone();
        self.global.order = self.spaces.iter().map(|s| s.0.clone()).collect();
        let _ = persist::save_json(&self.engine.dirs.state.join("state.json"), &self.global);
    }

    pub fn restore_layout(&mut self, startup: bool) {
        let layout = self.ws.layout.clone();
        let mut taken: HashSet<String> = HashSet::new();
        self.panes.clear();
        let restore = self.settings.restore_session || !startup;
        for (pi, p) in layout.panes.iter().enumerate() {
            self.panes.push(Pane::default());
            self.pane = pi;
            for (ti, t) in p.tabs.iter().enumerate() {
                if t.view {
                    let Some(l) = t.location.clone().filter(|_| restore) else { continue };
                    let kind = viewer::by_name(&l.path).unwrap_or(viewer::Kind::Picture);
                    let mut tab = self.viewer_tab(l, kind, None, t.scroll_line as f32);
                    (tab.temporary, tab.view.want_focus) = (t.temporary, ti == p.active && pi == layout.active_pane);
                    self.panes[pi].tabs.push(tab);
                    continue;
                }
                taken.insert(t.key.clone());
                // Another workspace may show the same document already.
                let live = self.docs.iter().find(|d| d.1.d.key == t.key).map(|d| *d.0);
                let doc = if let Some(d) = live { d } else { match self.recovery.load(&t.key) {
                    Some(s) => { let id = self.add_doc(Document::restore(s)); self.docs.get_mut(&id).unwrap().has_recovery = true; id }
                    None => match &t.location {
                        Some(l) if restore => match self.find_doc(l) {
                            Some(d) => d,
                            // Content arrives later; the tab appears at once.
                            None => { let id = self.placeholder(l.clone()); self.docs.get_mut(&id).unwrap().d.key = t.key.clone(); id }
                        },
                        _ => continue,
                    },
                } };
                if live.is_none() {
                let b = &mut self.docs.get_mut(&doc).unwrap().d.buffer;
                b.set_sels(vec![relay_core::buffer::Sel::caret(t.cursor.min(b.len()))]);
                }
                let mut tab = self.new_tab(TabKind::Doc(doc));
                tab.view.scroll.y = t.scroll_line as f32;
                (tab.preview, tab.temporary) = (t.preview, t.temporary);
                tab.view.want_focus = ti == p.active && pi == layout.active_pane;
                self.panes[pi].tabs.push(tab);
                if live.is_none() && self.docs[&doc].d.base.is_none() && self.docs[&doc].d.location.is_some() && !self.docs[&doc].has_recovery {
                    self.docs.get_mut(&doc).unwrap().restore_cursor = t.cursor;
                    self.fill_placeholder(doc);
                }
            }
            self.panes[pi].active = p.active.min(self.panes[pi].tabs.len().saturating_sub(1));
        }
        if self.panes.is_empty() { self.panes.push(Pane::default()); }
        self.split = layout.arrangement();
        self.pane = layout.active_pane.min(self.panes.len() - 1);
        // Panes stay where they were; only without a session to restore are they pointless.
        if !restore { for i in (0..self.panes.len()).rev() { if self.panes[i].tabs.is_empty() { self.remove_pane(i); } } }
        if startup {
            // Unsaved work that no workspace refers to must still come back.
            for (id, _) in self.store.list() {
                if let Some(w) = self.store.load(&id) { taken.extend(w.layout.panes.into_iter().flat_map(|p| p.tabs).map(|t| t.key)); }
            }
            for s in self.recovery.all().into_iter().filter(|s| !taken.contains(&s.key)) {
                self.recovered_tab(Document::restore(s));
            }
        }
        // Shells do not outlive the application.
        if self.terms.is_empty() && self.build.is_none() { self.ws.layout.terminal = false; }
        self.untitled = self.untitled.max(self.docs.values().filter(|d| d.d.location.is_none()).count());
        self.refresh_tree(None);
        self.on_tab_shown();
        self.check_visible_views();
    }

    /// Adds a tab for unsaved text from an earlier run.
    pub fn recovered_tab(&mut self, d: Document) {
        let id = self.add_doc(d);
        self.docs.get_mut(&id).unwrap().has_recovery = true;
        let t = self.new_tab(TabKind::Doc(id));
        self.panes[self.pane].tabs.push(t);
    }

    fn placeholder(&mut self, l: Location) -> DocId {
        let mut d = Document::for_new_file(l);
        d.buffer.mark_saved(d.buffer.revision());
        let id = self.add_doc(d);
        self.docs.get_mut(&id).unwrap().waiting = true;
        id
    }
    fn fill_placeholder(&mut self, id: DocId) {
        let cursor = self.docs[&id].restore_cursor;
        let l = self.docs[&id].d.location.clone().unwrap();
        let (m, limit, l2, online) = (self.engine.machine(&l.machine), self.settings.max_file_mb << 20, l.clone(), self.engine.state(&l.machine).online());
        if !online { return; }
        self.task(async move { sync::load(&*m, &l2.path, limit).await }, move |a, r| {
            match r.map_err(|e| e.to_string()).and_then(|x| Document::from_loaded(l.clone(), x, None).map_err(|e| e.to_string())) {
                Ok(new) => {
                    let Some(d) = a.docs.get_mut(&id).filter(|d| d.d.base.is_none() && d.d.buffer.is_empty()) else { return };
                    let key = std::mem::take(&mut d.d.key);
                    d.d = Document { key, ..new };
                    let n = d.d.buffer.len();
                    d.d.buffer.set_sels(vec![relay_core::buffer::Sel::caret(cursor.min(n))]);
                    d.spans = vec![Arc::from([]); d.d.buffer.lines()];
                    a.highlight(id, 0);
                    a.refresh_doc_git(id);
                }
                // Somebody has started to write there.
                Err(e) if a.docs.get(&id).is_some_and(|d| d.d.dirty() || !d.d.buffer.is_empty()) => { let n = a.describe(&l); a.error(format!("{n}: {e}")); }
                Err(e) => {
                    let tabs: Vec<u64> = a.all_tabs().filter(|t| t.doc() == Some(id)).map(|t| t.id).collect();
                    let n = a.describe(&l);
                    a.error(format!("{n}: {e}"));
                    for t in tabs { a.drop_tab(t); }
                }
            }
        });
    }
    /// A restored tab whose content has not been fetched yet.
    pub fn is_placeholder(&self, id: DocId) -> bool {
        self.docs.get(&id).is_some_and(|d| d.waiting && d.d.base.is_none() && d.d.location.as_ref().is_some_and(|l| !l.machine.is_local()) && d.d.buffer.is_empty() && !d.d.dirty())
    }

    pub fn add_root(&mut self, l: Location) {
        self.ws.add_root(&l);
        self.ws.layout.sidebar = true;
        self.ws.layout.collapsed_machines.remove(&l.machine);
        self.ws.layout.expanded.insert(l.clone());
        self.refresh_dir(l);
    }

    /// Writes recovery files for documents with unsaved state.
    fn flush_recovery(&mut self, all: bool) {
        let ids: Vec<DocId> = self.docs.iter().filter(|(_, d)| d.recover && (all || d.changed_at.is_some_and(|t| t.elapsed() > Duration::from_millis(700)))).map(|d| *d.0).collect();
        for id in ids {
            let may = self.docs[&id].d.location.as_ref().is_none_or(|l| self.may_copy(l));
            let (r, post) = (self.recovery.clone(), self.poster());
            let d = self.docs.get_mut(&id).unwrap();
            d.recover = false;
            // Decided here, in this order, whatever order the workers take.
            let ticket = r.ticket();
            if may && worth_keeping(d) {
                d.has_recovery = true;
                let s = d.d.snapshot();
                let write = move || {
                    let r = r.store(ticket, &s).map_err(|e| e.to_string());
                    if let Err(e) = &r { log::error!("cannot write recovery data: {e}"); }
                    post(Box::new(move |a| a.recovery_written(id, r)));
                };
                if all { write() } else { self.engine.rt.spawn_blocking(write); }
            } else if d.has_recovery {
                (d.has_recovery, d.unkept) = (false, false);
                let k = d.d.key.clone();
                r.leave(&k);
                let clear = move || if let Err(e) = r.clear(ticket, &k) { log::warn!("cannot remove recovery data: {e}"); };
                if all { clear() } else { self.engine.rt.spawn_blocking(clear); }
            }
        }
    }
    fn recovery_written(&mut self, id: DocId, r: Result<(), String>) {
        let Some(d) = self.docs.get_mut(&id) else { return };
        d.unkept = r.is_err();
        let Err(e) = r else { return };
        // Tried again soon.
        if !d.recover { (d.recover, d.changed_at) = (true, Some(Instant::now() + Duration::from_secs(5))); }
        let n = d.d.title.clone();
        self.error(format!("The unsaved text of {n} cannot be kept safe on this computer: {e}. Save it soon."));
    }

    /// Asks before unsaved text would be lost, or put aside.
    fn may_quit(&mut self) -> bool {
        if self.quitting { return true; }
        let lost: Vec<String> = self.docs.values().filter(|d| worth_keeping(d) && (d.unkept || !d.d.location.as_ref().is_none_or(|l| self.may_copy(l)))).map(|d| d.d.title.clone()).collect();
        let dirty: Vec<String> = self.docs.values().filter(|d| worth_keeping(d)).map(|d| d.d.title.clone()).collect();
        let text = if !lost.is_empty() { format!("The changes to {} would be lost, as Relay has no copy of them on this computer.", lost.join(", ")) }
            else if !self.settings.restore_session && !dirty.is_empty() { format!("{} not saved. They will be offered again at the next start.", dirty.join(", ")) }
            else { return true };
        // Closing the window again and again does not stack up questions.
        if !self.dialogs.iter().any(|d| matches!(d, Dialog::Consent { title, .. } if title == QUIT)) { self.consent(QUIT, text, "Quit", |a| { a.quitting = true; a.ctx.send_viewport_cmd(egui::ViewportCommand::Close); }); }
        false
    }
    pub fn quit(&mut self) {
        if !self.may_quit() { return; }
        self.quitting = true;
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    // ---- per-frame work -------------------------------------------------

    /// Propagates buffer changes to everything derived from them.
    pub fn sync_doc(&mut self, id: DocId) {
        let Some(d) = self.docs.get_mut(&id) else { return };
        let changes = d.d.buffer.take_changes();
        if changes.is_empty() { return; }
        let from = changes.iter().map(|c| c.line).min().unwrap();
        for c in &changes {
            let end = (c.line + c.old_lines).min(d.spans.len());
            let keep = d.spans.get(c.line).cloned().unwrap_or(Arc::from([]));
            d.spans.splice(c.line.min(end)..end, std::iter::repeat_n(keep, c.new_lines));
        }
        d.spans.resize(d.d.buffer.lines(), Arc::from([]));
        d.spans_gen += 1;
        d.changed_at = Some(Instant::now());
        d.hunks_stale = true;
        d.recover = true;
        let edited = d.d.dirty();
        for v in self.all_tabs_mut().filter(|t| t.doc() == Some(id)) { for c in &changes { v.view.on_change(c); } }
        if let Some(f) = &mut self.find { f.stale = true; }
        self.highlight(id, from);
        if edited { self.keep_doc(id); }
    }

    pub fn logic(&mut self) {
        self.frame_start = Instant::now();
        while let Ok(m) = self.rx.try_recv() {
            self.session_dirty = true;
            match m {
                Msg::Do(f) => f(self),
                Msg::Spans(r) => if let Some(d) = self.docs.get_mut(&r.doc) && d.d.buffer.version == r.version {
                    let end = (r.start + r.lines.len()).min(d.spans.len());
                    if r.start < end { d.spans[r.start..end].clone_from_slice(&r.lines[..end - r.start]); d.spans_gen += 1; }
                },
                Msg::Engine(Event::State(id, s)) => self.on_state(id, s),
                Msg::Engine(Event::Metrics(id, m)) => { self.metrics.insert(id, m); }
                #[cfg(test)]
                Msg::Engine(e @ Event::Ask { .. }) if self.on_ask.is_some() => self.on_ask.as_ref().unwrap()(e),
                Msg::Engine(Event::Ask { host, question, reply }) => self.dialogs.push(Dialog::ask(host, question, reply)),
            }
        }
        let now = Instant::now();
        let ids: Vec<DocId> = self.docs.keys().copied().collect();
        for id in &ids { self.sync_doc(*id); }

        let mut wake: Option<Duration> = None;
        let mut soon = |d: Duration| wake = Some(wake.map_or(d, |w| w.min(d)));
        for id in &ids {
            let d = self.docs.get_mut(id).unwrap();
            let age = d.changed_at.map(|t| now.duration_since(t));
            if d.hunks_stale && let Some(age) = age {
                if age > Duration::from_millis(150) {
                    d.hunks_stale = false;
                    d.hunks = match &d.git_base { Some(b) if d.d.buffer.rope().len_bytes() < 2 << 20 => relay_core::git::hunks(b, &d.d.buffer.text()), _ => vec![] };
                } else { soon(Duration::from_millis(160)); }
            }
            if d.recover { soon(Duration::from_millis(750)); }
        }
        self.flush_recovery(false);

        let focused = self.ctx.input(|i| i.focused);
        let regained = focused && !self.was_focused;
        let lost = !focused && self.was_focused;
        self.was_focused = focused;
        if self.settings.auto_save != AutoSave::Off {
            let delay = Duration::from_millis(self.settings.auto_save_delay_ms.max(200));
            for id in &ids {
                let d = &self.docs[id];
                let ready = d.d.buffer.modified() && !d.d.saving && d.d.pending.is_none() && d.d.conflict.is_none() && !d.d.missing
                    && d.d.base.is_some() && d.d.location.as_ref().is_some_and(|l| !self.doc_read_only(*id, l));
                if !ready { continue; }
                let age = d.changed_at.map_or(Duration::MAX, |t| now.duration_since(t));
                match self.settings.auto_save {
                    AutoSave::Delay if age >= delay => self.save(*id),
                    AutoSave::Delay => { let w = delay - age + Duration::from_millis(10); wake = Some(wake.map_or(w, |x| x.min(w))); }
                    AutoSave::FocusChange if lost || self.doc_id() != Some(*id) => self.save(*id),
                    _ => {}
                }
            }
        }
        // Notice outside changes: at once on return, then at a gentle pace.
        if regained || (focused && self.last_poll.elapsed() > Duration::from_secs(4)) {
            self.last_poll = now;
            if regained { self.refresh_tree(None); } else {
                self.poll_tree();
                for r in self.git.keys().filter(|l| l.machine.is_local()).cloned().collect::<Vec<_>>() { self.refresh_repo(r); }
            }
            let visible: Vec<DocId> = self.panes.iter().filter_map(|p| p.tabs.get(p.active)?.doc()).collect();
            for id in visible { self.check(id, false); }
            self.check_visible_views();
        }
        if focused { let w = Duration::from_secs(4); wake = Some(wake.map_or(w, |x| x.min(w))); }

        if self.ctx.input(|i| !i.events.is_empty()) {
            // Input after a long sleep must not count before the vault is locked.
            self.lock_if_idle();
            (self.last_activity, self.active_at, self.session_dirty) = (now, std::time::SystemTime::now(), true);
        }
        if let Some(w) = self.lock_if_idle() { wake = Some(wake.map_or(w, |x| x.min(w))); }

        self.toasts.retain(|t| t.until > now);
        if let Some(t) = self.toasts.iter().map(|t| t.until).min() { let w = t - now + Duration::from_millis(20); wake = Some(wake.map_or(w, |x| x.min(w))); }
        if self.status.as_ref().is_some_and(|s| s.1.elapsed() > Duration::from_secs(6)) { self.status = None; }
        if self.session_dirty {
            let (age, due) = (self.session_at.elapsed(), Duration::from_secs(3));
            if age >= due { self.save_session(); } else { let w = due - age; wake = Some(wake.map_or(w, |x| x.min(w))); }
        }
        if !self.transfers.is_empty() { wake = Some(Duration::from_millis(120)); }
        if !self.waiting.is_empty() {
            self.end_waiting();
            let w = Duration::from_millis(500);
            wake = Some(wake.map_or(w, |x| x.min(w)));
        }
        if let Some(w) = wake { self.ctx.request_repaint_after(w); }

        if self.ctx.input(|i| i.viewport().close_requested()) && !self.may_quit() { self.ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose); }
        for f in self.ctx.input(|i| i.raw.dropped_files.clone()) {
            let p = f.path().to_string_lossy().into_owned(); self.open_arg(&p);
        }
    }

    pub fn shutdown(&mut self) {
        for d in self.docs.values_mut() { d.recover = true; }
        self.flush_recovery(true);
        self.recovery.finish();
        self.save_rooms();
        self.save_session();
        let engine = self.engine.clone();
        self.latex.shutdown(&engine);
        self.previews.end();
        for h in self.engine.hosts() { self.engine.disconnect(&MachineId(h.id)); }
    }

    // ---- git ------------------------------------------------------------

    pub fn refresh_doc_git(&mut self, id: DocId) {
        let Some(l) = self.docs.get(&id).and_then(|d| d.d.location.clone()) else { return };
        if !self.engine.state(&l.machine).online() { return; }
        let m = self.engine.machine(&l.machine);
        let p = l.path.clone();
        self.task(async move { relay_core::git::index_version(&*m, &p).await }, move |a, r| {
            let Some(d) = a.docs.get_mut(&id) else { return };
            if let Ok(b) = r {
                d.git_base = b.and_then(|b| text::decode(&b, None).ok()).map(|t| t.0);
                d.hunks_stale = true;
                d.changed_at.get_or_insert(Instant::now());
            }
        });
        if self.repo(&l).is_none() && let Some(p) = l.parent() { self.refresh_repo(p); }
    }
    pub fn refresh_repo_of(&mut self, l: &Location) {
        let r = self.repo(l).map(|r| r.0.clone()).or_else(|| l.parent());
        if let Some(r) = r { self.refresh_repo(r); }
    }
    pub fn refresh_repo(&mut self, dir: Location) {
        if !self.engine.state(&dir.machine).online() { return; }
        let m = self.engine.machine(&dir.machine);
        let w = self.ws.id.clone();
        self.task(async move { let r = relay_core::git::status(&*m, &dir.path).await; (dir, r) }, move |a, (dir, r)| match r {
            _ if a.ws.id != w => {}
            Ok(Some(s)) => { a.git.insert(Location::new(dir.machine, s.root.clone()), s); }
            Ok(None) => { a.git.remove(&dir); }
            Err(_) => {}
        });
    }

    // ---- editing commands on text --------------------------------------

    pub fn edit(&mut self, f: impl FnOnce(&mut relay_core::buffer::Buffer)) {
        let Some(l) = self.doc().map(|d| d.d.location.clone()) else { return };
        if l.is_some_and(|l| self.read_only(&l)) { return; }
        if let Some((d, v)) = self.both() && d.merge.is_none() { f(&mut d.d.buffer); v.reveal = Some(false); }
    }
    pub fn select(&mut self, f: impl FnOnce(&mut relay_core::buffer::Buffer)) {
        if let Some((d, v)) = self.both() { f(&mut d.d.buffer); v.reveal = Some(false); }
    }
}

const QUIT: &str = "Quit with unsaved changes?";
/// Has unsaved text that somebody would miss.
fn worth_keeping(d: &Doc) -> bool { d.d.dirty() && !(d.d.location.is_none() && d.d.buffer.is_empty()) }
fn d_syntax(a: &App, id: DocId) -> String { a.docs.get(&id).map(|d| d.d.syntax.clone()).unwrap_or_default() }

pub fn dirs_home() -> std::path::PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(Into::into).unwrap_or_default()
}

async fn tokio_blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

fn tidy(b: &mut relay_core::buffer::Buffer, trim: bool, eof: bool) {
    use relay_core::buffer::Edit;
    let mut e = Vec::new();
    if trim {
        for l in 0..b.lines() {
            let (s, end) = (b.line_start(l), b.line_end(l));
            let n = b.line_text(l).trim_end_matches([' ', '\t']).chars().count();
            if s + n < end { e.push(Edit { range: s + n..end, text: String::new() }); }
        }
    }
    let n = b.len();
    if eof && n > 0 && b.char_at(n - 1) != Some('\n') { e.push(Edit { range: n..n, text: "\n".into() }); }
    if !e.is_empty() { b.edit_keeping_sels(e); }
}

/// Dispatches keyboard shortcuts before any widget sees them.
pub fn shortcuts(a: &mut App) {
    if a.dialogs.iter().any(|d| d.is_modal()) { return; }
    let (map, terminal, page) = (&a.keymap, a.term_focus, a.web_focus);
    let run = a.ctx.input_mut(|i| take_shortcuts(&mut i.events, map, terminal, page));
    for c in run { crate::commands::run(a, c); }
}

/// Removes shortcuts from the events and returns their commands.
fn take_shortcuts(events: &mut Vec<egui::Event>, map: &Keymap, terminal: bool, page: bool) -> Vec<Cmd> {
    let (mut run, mut eaten) = (Vec::new(), false);
    events.retain(|e| {
        let (key, physical_key, modifiers) = match e {
            egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => (key, physical_key, modifiers),
            // Alt+Shift+2 also arrives as the text it would type.
            egui::Event::Text(_) => return !eaten,
            _ => return true,
        };
        let m = egui::Modifiers { mac_cmd: modifiers.mac_cmd, command: modifiers.command, ..*modifiers };
        // Symbols move between layouts; letters are matched as typed only.
        let letter = key.name().len() == 1 && key.name().chars().all(|c| c.is_ascii_alphabetic());
        let c = map.get(m, *key).or_else(|| (!letter).then_some(*physical_key).flatten().and_then(|k| map.get(m, k)));
        // Copy and paste of terminals, whatever these keys do elsewhere.
        let clipboard = terminal && !cfg!(target_os = "macos") && m.ctrl && m.shift && !m.alt && matches!(key, egui::Key::C | egui::Key::V);
        eaten = match c {
            Some(_) if clipboard => false,
            // Shells need most control characters themselves.
            Some(c) if terminal && !m.shift && !matches!(c, Cmd::ToggleTerminal | Cmd::NextTab | Cmd::PrevTab | Cmd::QuickOpen | Cmd::Settings) && !(cfg!(target_os = "macos")) => false,
            // Undo and the like are meant for the field with the caret, not for the source beside it.
            Some(c) if page && c != Cmd::FindInFiles && (c.title().starts_with("Edit:") || c.title().starts_with("Selection:")) => false,
            Some(c) => { run.push(c); true }
            None => false,
        };
        !eaten
    });
    run
}

pub fn reopen_closed(a: &mut App) { if let Some(l) = a.closed.pop() { a.open(l); } }

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers};

    #[test]
    fn shortcuts_do_not_also_type() {
        let key = |key, physical, modifiers| Event::Key { key, physical_key: Some(physical), pressed: true, repeat: false, modifiers };
        let map = Keymap::new(&BTreeMap::new()).0;
        let alt = Modifiers::ALT | Modifiers::SHIFT;
        // As sent by a US and by a French keyboard, followed by ordinary typing.
        for (k, t) in [(Key::Num2, "@"), (Key::Num2, "2")] {
            let mut e = vec![key(k, Key::Num2, alt), Event::Text(t.into()), key(Key::X, Key::X, Modifiers::NONE), Event::Text("x".into())];
            assert_eq!(take_shortcuts(&mut e, &map, false, false), [Cmd::SplitRight]);
            assert_eq!(e.len(), 2);
            assert!(matches!(&e[1], Event::Text(t) if t == "x"));
        }
        // A terminal keeps its own keys for copying and pasting.
        if cfg!(target_os = "macos") { return; }
        for k in [Key::C, Key::V] {
            let mut e = vec![key(k, k, Modifiers::CTRL | Modifiers::SHIFT | Modifiers::COMMAND)];
            assert_eq!((take_shortcuts(&mut e, &map, true, false).len(), e.len()), (0, 1));
            assert_eq!(take_shortcuts(&mut e, &map, false, false).len(), 1);
        }
    }
}
