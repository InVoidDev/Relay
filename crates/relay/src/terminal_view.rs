//! The bottom panel: terminals and build output.

use crate::app::App;
use crate::icons::{self, Icon};
use crate::palette::{Entry, Palette};
use crate::theme::Theme;
use egui::{Align2, Color32, Event, EventFilter, FontId, Key, Modifiers, Rect, RichText, Sense, Ui, vec2};
use relay_core::build::Plan;
use relay_core::machine::ProcEvent;
use relay_core::terminal::alacritty_terminal::grid::{Dimensions, Scroll};
use relay_core::terminal::alacritty_terminal::index::{Column, Point, Side};
use relay_core::terminal::alacritty_terminal::selection::{Selection, SelectionType};
use relay_core::terminal::alacritty_terminal::term::{TermMode, cell::Flags, viewport_to_point};
use relay_core::terminal::alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use relay_core::terminal::{Size, Terminal};
use relay_core::{Location, MachineId, git};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

pub struct TermTab {
    pub id: u64,
    pub machine: MachineId,
    pub name: String,
    pub term: Option<Terminal>,
    pub error: Option<String>,
    pub focus: bool,
    /// The tmux session on the server that keeps this terminal alive.
    tmux: Option<String>,
    dir: Option<String>,
    scroll: f32,
    /// Text a program wants to put on the clipboard, and whether it may.
    clip: Option<String>,
    clip_ok: bool,
}

impl TermTab {
    pub fn trusted(&self) -> bool { self.clip_ok }
    /// Programs in it have to ask again.
    pub fn distrust(&mut self) { (self.clip, self.clip_ok) = (None, false); }
}

pub struct Build {
    pub name: String,
    pub location: Location,
    pub output: String,
    pub running: bool,
    code: Option<i32>,
    started: Instant,
    cancel: tokio::sync::watch::Sender<bool>,
    run: u64,
    dir: String,
    /// Where and what it runs. Shown when the mouse rests on the tab.
    pub command: String,
}
impl Build {
    pub fn cancel(&self) { self.cancel.send_replace(true); }
    /// A line of Relay itself, set apart from what the program wrote.
    fn say(&mut self, s: &str) { self.output.push_str(&format!("{}[{s}]\n", if self.output.is_empty() { "" } else { "\n" })); }
}

pub fn open(a: &mut App, machine: MachineId, dir: Option<String>) {
    a.ws.layout.terminal = true;
    if !machine.is_local() { a.ws.member_mut(&machine); if a.engine.state(&machine).online() { a.show_home_if_empty(&machine); } }
    // By default, start where the work is.
    let dir = dir.or_else(|| {
        let near = a.doc().and_then(|d| d.d.location.as_ref()).filter(|l| l.machine == machine).and_then(|l| a.ws.root_of(l));
        near.or_else(|| a.ws.roots().find(|r| r.machine == machine)).map(|r| r.path)
    });
    let id = a.id();
    let n = a.terms.iter().filter(|t| t.machine == machine).count();
    let title = a.engine.title(&machine);
    let name = if n == 0 { title } else { format!("{title} {}", n + 1) };
    // The first free number: an earlier tab may have been closed, and two tabs
    // must not mirror one session.
    let tmux = a.engine.host(&machine.0).filter(|h| h.tmux).and_then(|_| {
        (1..).map(|i| format!("relay-{i}")).find(|s| !a.all_terms().any(|t| t.machine == machine && t.tmux.as_ref() == Some(s)))
    });
    a.terms.push(TermTab { id, machine, name, term: None, error: None, focus: true, tmux, dir, scroll: 0.0, clip: None, clip_ok: false });
    a.term_active = a.terms.len() - 1;
    crate::commands::unfocus_editor(a);
    start_shell(a, id);
}

/// Dropping a terminal only detaches from tmux; closing it means ending it.
pub fn end_session(a: &App, t: &TermTab) {
    let Some(s) = t.tmux.clone().filter(|_| t.term.as_ref().is_some_and(|t| !t.exited())) else { return };
    let m = a.engine.machine(&t.machine);
    a.task(async move { m.exec(&relay_core::machine::Job::program("tmux", ["kill-session".into(), "-t".into(), format!("={s}")])).await }, |_, r| if let Err(e) = r { log::warn!("ending tmux session: {e}"); });
}

/// Attaches again to the tmux sessions that a dropped connection left running.
pub fn reattach(a: &mut App, machine: &MachineId) {
    let ids: Vec<u64> = a.all_terms().filter(|t| t.machine == *machine && t.tmux.is_some() && t.term.as_ref().is_some_and(|x| x.lost())).map(|t| t.id).collect();
    for id in ids { start_shell(a, id); }
}

fn start_shell(a: &mut App, id: u64) {
    let Some((machine, dir, tmux)) = a.all_terms().find(|t| t.id == id).map(|t| (t.machine.clone(), t.dir.clone(), t.tmux.clone())) else { return };
    let (size, back) = (Size { cols: 80, rows: 24 }, a.settings.terminal_scrollback);
    let ctx = a.ctx.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
    let set = move |a: &mut App, r: Result<Terminal, String>| if let Some(t) = a.all_terms_mut().find(|t| t.id == id) {
        match r { Ok(x) => t.term = Some(x), Err(e) => t.error = Some(e) }
    };
    if machine.is_local() {
        let shell = a.settings.terminal_shell.clone();
        a.blocking(move || Terminal::local(dir.as_deref(), &shell, size, back, wake).map_err(|e| e.to_string()), set);
        return;
    }
    a.connect(&machine);
    let m = a.engine.ssh(&machine);
    a.task(async move {
        let mut s = m.state.subscribe();
        // Wait while connecting, including for the user's password.
        let up = tokio::time::timeout(std::time::Duration::from_secs(120), async { s.wait_for(|s| s.online()).await.is_ok() }).await == Ok(true);
        if !up { return Err("not connected".into()); }
        Terminal::remote(&m, dir.as_deref(), tmux.as_deref(), size, back, wake).await.map_err(|e| e.to_string())
    }, set);
}

/// Runs the document's build system on the machine that stores it.
pub fn build(a: &mut App, choose: bool) {
    let Some((id, d)) = a.doc_id().zip(a.doc()) else { return };
    let Some(l) = d.d.location.clone() else { return a.note("Save the file before running it") };
    // A build writes beside the file, not into it.
    if a.deny_read_only(&l.parent().unwrap_or(l.clone())) { return; }
    if !a.engine.state(&l.machine).online() { let t = a.engine.title(&l.machine); return a.error(format!("{} is stored on {t}, which is not connected", l.name())); }
    if a.build.as_ref().is_some_and(|b| b.running) { return a.note("A build is already running"); }
    a.after_save(id, Box::new(move |a| {
        let (m, user) = (a.engine.machine(&l.machine), a.settings.build_systems.clone());
        a.task(async move { let c = relay_core::build::candidates(&*m, &l, &user).await; (l, c) }, move |a, (l, c)| {
            let key = format!("{}\0{}", l.machine, relay_core::path::extension(&l.path));
            if c.is_empty() { return a.error(format!("No build system for {}. Add one in Settings.", l.name())); }
            if choose {
                let e = c.into_iter().map(|p| { let (l, k) = (l.clone(), key.clone()); let d = p.display.clone(); Entry::new(&p.name.clone(), &d, move |a: &mut App| { a.build_choice.insert(k, p.name.clone()); start(a, l, p) }) }).collect();
                a.palette = Some(Palette::list("Build with", e));
            } else {
                let i = a.build_choice.get(&key).and_then(|n| c.iter().position(|p| p.name == *n)).unwrap_or(0);
                let p = c.into_iter().nth(i).unwrap();
                start(a, l, p);
            }
        });
    }));
}

fn start(a: &mut App, l: Location, p: Plan) {
    if a.deny_read_only(&Location::new(l.machine.clone(), p.dir.clone())) { return; }
    let run = a.id();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    a.build = Some(Build { name: p.name, location: l.clone(), output: String::new(), command: format!("{} · {}\n{}", a.engine.title(&l.machine), p.dir, p.display), running: true, code: None, started: Instant::now(), cancel, run, dir: p.dir });
    a.ws.layout.terminal = true;
    a.term_active = usize::MAX;
    let m = a.engine.machine(&l.machine);
    a.task(async move { m.spawn(&p.job, tx, cancelled).await }, move |a, r| if let Some(b) = a.all_builds_mut().find(|b| b.run == run) {
        if let Err(e) = r { b.say(&format!("could not finish: {e}")); }
        b.running = false;
    });
    let post = a.poster();
    a.engine.rt.spawn(async move {
        let mut rest = Vec::new();
        while let Some(e) = rx.recv().await {
            match e {
                ProcEvent::Output(b) => {
                    rest.extend(b);
                    // Hold back an incomplete character until its end arrives.
                    let n = match std::str::from_utf8(&rest) { Err(e) if e.error_len().is_none() => e.valid_up_to(), _ => rest.len() };
                    let tail = rest.split_off(n);
                    let s = clean(&String::from_utf8_lossy(&std::mem::replace(&mut rest, tail)));
                    post(Box::new(move |a| if let Some(b) = a.all_builds_mut().find(|b| b.run == run) {
                        b.output.push_str(&s);
                        if b.output.len() > 2_000_000 { let mut k = b.output.len() - 1_500_000; while !b.output.is_char_boundary(k) { k += 1; } b.output.drain(..k); }
                    }));
                }
                ProcEvent::Exit(c) => post(Box::new(move |a| {
                    let ended = a.all_builds_mut().find(|b| b.run == run).map(|b| {
                        let how = if *b.cancel.borrow() { "cancelled".into() } else { match c { Some(0) => "finished".into(), Some(c) => format!("failed with exit code {c}"), None => "terminated".into() } };
                        b.say(&format!("{how} in {}", relay_core::build::duration(b.started.elapsed())));
                        (b.code, b.running) = (c, false);
                        b.location.clone()
                    });
                    if let Some(l) = ended { a.refresh_repo_of(&l); }
                })),
            }
        }
    });
}

fn clean(s: &str) -> String {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new("\x1b(?:\\[[0-?]*[ -/]*[@-~]|\\][^\x07\x1b]*(?:\x07|\x1b\\\\)|[@-Z\\\\-_])").unwrap());
    RE.replace_all(s, "").replace("\r\n", "\n").replace('\r', "\n")
}

/// Closes a terminal, after a question if something may still run in it.
pub fn close_tab(a: &mut App, i: usize) {
    let x = &a.terms[i];
    let live = x.term.as_ref().is_some_and(|t| !t.exited());
    let id = x.id;
    let drop_it = move |a: &mut App| {
        if let Some(t) = a.terms.iter().find(|t| t.id == id) { end_session(a, t); }
        a.terms.retain(|t| t.id != id); if a.terms.is_empty() && a.build.is_none() { a.ws.layout.terminal = false; crate::commands::focus_editor(a); }
    };
    if live && a.settings.ask_before_closing_shell { let n = x.name.clone(); a.confirm("Close terminal?", format!("Programs running in “{n}” will be ended."), "Close", drop_it); } else { drop_it(a); }
}

pub fn panel(a: &mut App, ui: &mut Ui) {
    // The panel keeps its size whatever it shows.
    ui.set_min_size(ui.available_size());
    let t = a.theme.clone();
    let mut close = None;
    let show_build = a.build.is_some() && (a.term_active >= a.terms.len());
    if !show_build && a.term_active >= a.terms.len() { a.term_active = a.terms.len().saturating_sub(1); }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.set_height(26.0);
        ui.add_space(6.0);
        if let Some(b) = &a.build {
            let mark = if b.running { t.modified } else if b.code == Some(0) { t.added } else { t.deleted };
            let r = tab(ui, &t, show_build, &format!("{} — {}", b.name, a.engine.title(&b.location.machine)), (Icon::Dot, mark), !b.running, &b.command);
            if r.0 { a.term_active = usize::MAX; }
            if r.1 { a.build = None; }
        }
        for (i, x) in a.terms.iter().enumerate() {
            let dead = x.error.is_some() || x.term.as_ref().is_some_and(|t| t.exited());
            let icon = if x.machine.is_local() { Icon::Laptop } else { Icon::Server };
            let r = tab(ui, &t, !show_build && a.term_active == i, &x.name, (icon, if dead { t.deleted } else { t.accent }), true, "");
            if r.0 { a.term_active = i; close = None; }
            if r.1 { close = Some(i); }
        }
        let plus = icons::button(ui, Icon::Plus, t.muted, "New terminal");
        egui::Popup::menu(&plus).show(|ui| {
            if ui.button("Local shell").clicked() { open(a, MachineId::local(), None); ui.close(); }
            for h in a.engine.hosts() {
                let id = MachineId(h.id.clone());
                let on = a.engine.state(&id).online();
                if on && ui.button(h.title()).clicked() { open(a, id, None); ui.close(); }
            }
            if ui.button("Other server…").clicked() { crate::commands::run(a, crate::keys::Cmd::NewTerminal); ui.close(); }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(6.0);
            if icons::button(ui, Icon::Close, t.muted, "Hide panel (processes keep running)").clicked() { a.ws.layout.terminal = false; crate::commands::focus_editor(a); }
            if show_build && let Some(b) = &a.build {
                if b.running { if ui.small_button("Cancel").clicked() { b.cancel(); } } else if ui.small_button("Copy").clicked() { ui.ctx().copy_text(b.output.clone()); }
            }
        });
    });
    if let Some(i) = close { return close_tab(a, i); }
    let area = ui.available_rect_before_wrap();
    ui.painter().rect_filled(area, 0.0, t.editor);
    if show_build { build_output(a, ui); return; }
    let i = a.term_active;
    let font = FontId::monospace(a.settings.terminal_font_size);
    let modal = !a.dialogs.is_empty() || a.palette.is_some();
    let Some(x) = a.terms.get_mut(i) else { return };
    let (id, name) = (x.id, x.name.clone());
    if let Some(e) = &x.error { ui.label(RichText::new(format!("  {name}: {e}")).color(t.deleted)); return; }
    let Some(term) = &mut x.term else { ui.label(RichText::new(format!("  Connecting to {name}…")).color(t.muted)); return };
    let resp = ui.interact(area, egui::Id::unique(("term", id)), Sense::click_and_drag());
    let mut focus = std::mem::take(&mut x.focus) || resp.clicked() || resp.drag_started();
    resp.context_menu(|ui| {
        let mac = cfg!(target_os = "macos");
        let mut item = |label: &str, key: &str, on: bool| { let r = ui.add_enabled(on, egui::Button::new(label).shortcut_text(key.to_owned())).clicked(); if r { ui.close(); focus = true; } r };
        let some = selected(term).is_some();
        if item("Copy", if mac { "⌘C" } else { "Ctrl+Shift+C" }, some) && let Some(s) = selected(term) { a.ctx.copy_text(s); }
        if item("Paste", if mac { "⌘V" } else { "Ctrl+Shift+V" }, true) { a.ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste); }
        if item("Select All", "", true) {
            let mut l = term.term.lock();
            let (from, to) = (Point::new(l.topmost_line(), Column(0)), Point::new(l.bottommost_line(), l.last_column()));
            let mut s = Selection::new(SelectionType::Simple, from, Side::Left);
            s.update(to, Side::Right);
            l.selection = Some(s);
        }
    });
    if focus { resp.request_focus(); }
    a.term_focus = ui.memory(|m| m.has_focus(resp.id)) && !modal;
    if let Some(s) = term.take_clipboard().filter(|s| !s.is_empty()) { x.clip = Some(s); }
    // What is on the clipboard may be pasted anywhere, so a program on a
    // server cannot simply replace it.
    let mut inner = area.shrink2(vec2(8.0, 3.0));
    let bar = x.clip.is_some().then(|| { let (b, rest) = inner.split_top_bottom_at_y(inner.min.y + 26.0); inner = rest; b });
    let pasted = terminal(ui, &t, inner, &resp, term, &mut x.scroll, &font);
    let (machine, clip, allowed) = (x.machine.clone(), x.clip.clone(), x.clip_ok);
    if let (Some(b), Some(s)) = (bar, clip) { clipboard_bar(a, ui, b, id, &machine, s, allowed); }
    if let Some(s) = pasted {
        let n = s.trim_end().split('\r').count();
        let shown: String = s.replace('\r', "\n").chars().take(1500).collect();
        let (title, what) = if n == 1 { ("Paste and run this line?".to_owned(), "It ends with a line break, which") } else { (format!("Paste {n} lines?"), "Each line") };
        let write = move |a: &mut App, s: String| if a.all_terms_mut().find(|t| t.id == id).and_then(|t| { t.focus = true; t.term.as_ref() }).is_some_and(|t| !t.write(s)) { a.error("The program in this terminal does not read what it is sent, so nothing more was pasted."); };
        let whole = s.clone();
        let mut buttons: Vec<crate::dialogs::Button> = vec![("Paste".into(), Box::new(move |a: &mut App| write(a, whole)))];
        if n == 1 { buttons.push(("Paste Without Line Break".into(), Box::new(move |a: &mut App| write(a, s.trim_end().to_owned())))); }
        a.dialogs.push(crate::dialogs::Dialog::Consent { title, text: format!("{what} is treated by the program in “{name}” as if you had typed it and pressed Enter:\n\n{shown}{}", if shown.len() < 1500 { "" } else { "…" }), buttons });
    }
}

/// Asks whether a terminal may set the clipboard. Not a dialog: whoever is
/// typing in the terminal must not answer by accident.
fn clipboard_bar(a: &mut App, ui: &mut Ui, area: Rect, id: u64, machine: &MachineId, s: String, allowed: bool) {
    let place = Location::new(machine.clone(), "/");
    let set = |a: &mut App, copy: bool, always: bool| if let Some(x) = a.terms.iter_mut().find(|x| x.id == id) {
        x.clip = None;
        x.clip_ok |= always;
        if copy { a.ctx.copy_text(s.clone()); a.note("A program in the terminal set the clipboard"); }
    };
    if allowed || a.trusts("clipboard", &place, &[]) { return set(a, true, false); }
    let t = a.theme.clone();
    let title = a.engine.title(machine);
    let preview: String = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
    let more = if s.lines().count() > 1 { format!(" ({} lines)", s.lines().count()) } else { String::new() };
    ui.painter().rect_filled(area, 4.0, t.raised);
    ui.scope_builder(egui::UiBuilder::new().max_rect(area.shrink2(vec2(8.0, 0.0))).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
        if ui.small_button("No").clicked() { set(a, false, false); }
        if ui.small_button(format!("Always for {title}")).clicked() { a.trust("clipboard", place, vec![]); set(a, true, true); }
        if ui.small_button("Allow Here").on_hover_text("Until this terminal is closed").clicked() { set(a, true, true); }
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| ui.add(egui::Label::new(RichText::new(format!("A program wants to set your clipboard to: {preview}{more}")).size(12.0)).truncate()));
    });
}

/// The selected text, if any.
fn selected(term: &Terminal) -> Option<String> { term.term.lock().selection_to_string().filter(|s| !s.is_empty()) }

fn tab(ui: &mut Ui, t: &Theme, on: bool, name: &str, (icon, mark): (Icon, Color32), closable: bool, tip: &str) -> (bool, bool) {
    let g = ui.painter().layout_no_wrap(name.into(), FontId::proportional(12.0), if on { t.text } else { t.muted });
    let (r, resp) = ui.allocate_exact_size(vec2(g.size().x + 48.0, 22.0), Sense::click());
    let k = crate::motion::hover(ui.ctx(), resp.id, resp.hovered() && !on);
    let sel = crate::motion::slide(ui.ctx(), resp.id.with("on"), on);
    ui.painter().rect_filled(r, 4.0, crate::motion::tint(t.hover, k).lerp_to_gamma(t.selected, sel));
    let i = Rect::from_center_size(r.left_center() + vec2(12.0, 0.0), vec2(12.0, 12.0));
    icons::paint(ui.painter(), i, icon, mark);
    let y = r.center().y - g.size().y / 2.0;
    ui.painter().galley(egui::pos2(r.min.x + 22.0, y), g, t.text);
    let x = Rect::from_center_size(r.right_center() - vec2(12.0, 0.0), vec2(16.0, 16.0));
    let c = ui.interact(x, resp.id.with("x"), Sense::click());
    if closable && (resp.hovered() || c.hovered()) { icons::paint(ui.painter(), x.shrink(3.5), Icon::Close, if c.hovered() { t.text } else { t.muted }); }
    let resp = if tip.is_empty() { resp } else { resp.on_hover_text(tip) };
    (resp.clicked() && !c.clicked(), closable && (c.clicked() || resp.middle_clicked()))
}

fn build_output(a: &mut App, ui: &mut Ui) {
    static LINK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?:File "([^"]+)", line (\d+))|((?:/|\./|\.\./)?[\w.@~+-][\w./@~+-]*\.\w+):(\d+)"#).unwrap());
    let t = a.theme.clone();
    let Some(b) = &a.build else { return };
    let lines: Vec<&str> = b.output.lines().collect();
    let font = FontId::monospace(a.settings.terminal_font_size);
    let rh = (font.size * 1.35).round();
    let mut go = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    egui::ScrollArea::both().auto_shrink(false).stick_to_bottom(true).show_rows(ui, rh, lines.len(), |ui, r| for l in &lines[r] {
        let m = LINK.captures(l);
        let g = ui.painter().layout_no_wrap((*l).into(), font.clone(), if l.starts_with('[') { t.muted } else { t.text });
        let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x.max(ui.available_width()) + 16.0, rh), Sense::click());
        if m.is_some() && resp.hovered() { ui.painter().rect_filled(rect, 0.0, t.hover); ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
        ui.painter().galley(rect.min + vec2(10.0, 0.0), g, t.text);
        if let Some(c) = m && resp.clicked() {
            let (f, n) = c.get(1).zip(c.get(2)).or(c.get(3).zip(c.get(4))).unwrap();
            let p = if f.as_str().starts_with('/') { f.as_str().to_owned() } else { relay_core::path::normalize(&relay_core::path::join(&b.dir, f.as_str())) };
            go = Some((Location::new(b.location.machine.clone(), p), n.as_str().parse::<usize>().unwrap_or(1)));
        }
    });
    if let Some((l, n)) = go { a.open_at(l, Some(n.saturating_sub(1))); }
}

fn indexed(i: u8, t: &Theme) -> Color32 {
    match i {
        0..16 => t.ansi(i),
        16..232 => { let n = i - 16; let c = |v: u8| if v == 0 { 0 } else { 55 + v * 40 }; Color32::from_rgb(c(n / 36), c(n / 6 % 6), c(n % 6)) }
        _ => Color32::from_gray(8 + (i - 232) * 10),
    }
}

fn color(c: Color, t: &Theme, bold: bool) -> Color32 {
    match c {
        Color::Spec(r) => Color32::from_rgb(r.r, r.g, r.b),
        Color::Indexed(i) => indexed(i, t),
        Color::Named(n) => match n {
            NamedColor::Background => t.editor,
            NamedColor::Cursor => t.caret,
            n if (n as usize) < 16 => {
                let i = n as u8;
                t.ansi(if bold && i < 8 { i + 8 } else { i })
            }
            n if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&(n as usize)) => t.ansi((n as usize - NamedColor::DimBlack as usize) as u8).gamma_multiply(0.7),
            _ => t.text,
        },
    }
}

fn terminal(ui: &mut Ui, t: &Theme, area: Rect, resp: &egui::Response, term: &mut Terminal, scroll: &mut f32, font: &FontId) -> Option<String> {
    let mut ask = None;
    let (cw, ch) = ui.painter().fonts_mut(|f| (f.glyph_width(font, 'm'), f.row_height(font)));
    let ch = ch.ceil();
    term.resize(Size { cols: (area.width() / cw).max(2.0) as u16, rows: (area.height() / ch).max(1.0) as u16 });
    // Keys typed just before the window lost focus still count.
    let (keys, focused) = (ui.memory(|m| m.has_focus(resp.id)), resp.has_focus());
    let mode = *term.term.lock().mode();
    if keys {
        if resp.gained_focus() { ui.ctx().request_repaint(); }
        ui.memory_mut(|m| m.set_focus_lock_filter(resp.id, EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        for e in ui.input(|i| i.events.clone()) { if let Some(s) = input(ui, term, e, mode) { ask = Some(s); } }
    }
    let pointer = ui.input(|i| i.pointer.latest_pos()).unwrap_or(area.min);
    let mut lock = term.term.lock();
    let cols = lock.columns();
    let lines = lock.screen_lines();
    let at = |offset: usize| {
        let x = ((pointer.x - area.min.x) / cw).max(0.0);
        let y = (((pointer.y - area.min.y) / ch).max(0.0) as usize).min(lines - 1);
        (viewport_to_point(offset, Point::new(y, Column((x as usize).min(cols - 1)))), if x.fract() > 0.5 { Side::Right } else { Side::Left })
    };
    let (p, side) = at(lock.grid().display_offset());
    if resp.contains_pointer() {
        *scroll += ui.input(|i| i.smooth_scroll_delta.y) / ch;
        let n = scroll.trunc() as i32;
        if n != 0 {
            *scroll -= n as f32;
            if mode.contains(TermMode::ALT_SCREEN) {
                // Full-screen programs scroll with the arrow keys.
                let k = if mode.contains(TermMode::APP_CURSOR) { "\x1bO" } else { "\x1b[" };
                term.write(format!("{k}{}", if n > 0 { "A" } else { "B" }).repeat(n.unsigned_abs() as usize));
            } else { lock.scroll_display(Scroll::Delta(n)); }
        }
    }
    let double = resp.double_clicked();
    let triple = resp.triple_clicked();
    if double || triple {
        let mut s = Selection::new(if triple { SelectionType::Lines } else { SelectionType::Semantic }, p, side);
        s.update(p, side);
        lock.selection = Some(s);
    } else if resp.drag_started_by(egui::PointerButton::Primary) {
        let from = ui.input(|i| i.pointer.press_origin()).unwrap_or(pointer);
        let x = ((from.x - area.min.x) / cw).max(0.0);
        let y = (((from.y - area.min.y) / ch).max(0.0) as usize).min(lock.screen_lines() - 1);
        let q = viewport_to_point(lock.grid().display_offset(), Point::new(y, Column((x as usize).min(cols - 1))));
        lock.selection = Some(Selection::new(SelectionType::Simple, q, if x.fract() > 0.5 { Side::Right } else { Side::Left }));
    } else if resp.dragged_by(egui::PointerButton::Primary) {
        // Beyond the edge, earlier or later output comes into view.
        let past = if pointer.y < area.min.y { 1 } else if pointer.y > area.max.y { -1 } else { 0 };
        if past != 0 && !mode.contains(TermMode::ALT_SCREEN) { lock.scroll_display(Scroll::Delta(past)); ui.ctx().request_repaint(); }
        let (p, side) = at(lock.grid().display_offset());
        if let Some(s) = &mut lock.selection { s.update(p, side); }
    }
    else if resp.clicked() { lock.selection = None; }

    let c = lock.renderable_content();
    let painter = ui.painter().with_clip_rect(area.expand(2.0));
    let (offset, sel) = (c.display_offset as i32, c.selection);
    let pos = |line: i32, col: usize| area.min + vec2(col as f32 * cw, (line + offset) as f32 * ch);
    // Batch neighbouring cells of equal style into one text run.
    let mut run = String::new();
    let mut start = (0i32, 0usize);
    let mut style = (t.text, Flags::empty());
    let mut next = (i32::MIN, 0usize);
    let flush = |run: &mut String, start: (i32, usize), style: (Color32, Flags)| {
        if run.trim().is_empty() { run.clear(); return; }
        let f = egui::TextFormat { font_id: font.clone(), color: style.0, italics: style.1.contains(Flags::ITALIC),
            underline: if style.1.intersects(Flags::ALL_UNDERLINES) { egui::Stroke::new(1.0, style.0) } else { egui::Stroke::NONE },
            strikethrough: if style.1.contains(Flags::STRIKEOUT) { egui::Stroke::new(1.0, style.0) } else { egui::Stroke::NONE }, ..Default::default() };
        let g = painter.layout_job(egui::text::LayoutJob::single_section(std::mem::take(run), f));
        painter.galley(pos(start.0, start.1), g, style.0);
    };
    for cell in c.display_iter {
        let (line, col) = (cell.point.line.0, cell.point.column.0);
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) { continue; }
        let (mut fg, mut bg) = (color(cell.fg, t, cell.flags.contains(Flags::BOLD)), color(cell.bg, t, false));
        if cell.flags.contains(Flags::INVERSE) { std::mem::swap(&mut fg, &mut bg); }
        if cell.flags.contains(Flags::DIM) { fg = fg.gamma_multiply(0.7); }
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let selected = sel.is_some_and(|s| s.contains(cell.point));
        if selected { bg = t.selection; }
        if bg != t.editor {
            painter.rect_filled(Rect::from_min_size(pos(line, col), vec2(cw * if wide { 2.0 } else { 1.0 } + 0.5, ch)), 0.0, bg);
        }
        let s = (fg, cell.flags & (Flags::ITALIC | Flags::ALL_UNDERLINES | Flags::STRIKEOUT));
        // Characters outside the main font may have another width.
        let special = !cell.c.is_ascii();
        if s != style || (line, col) != next || special { flush(&mut run, start, style); start = (line, col); style = s; }
        run.push(if cell.flags.contains(Flags::HIDDEN) { ' ' } else { cell.c });
        if let Some(z) = cell.zerowidth() { run.extend(z); }
        next = if special { flush(&mut run, start, style); (i32::MIN, 0) } else { (line, col + 1) };
    }
    flush(&mut run, start, style);
    if c.cursor.shape != CursorShape::Hidden {
        let r = Rect::from_min_size(pos(c.cursor.point.line.0, c.cursor.point.column.0), vec2(cw, ch));
        if !focused { painter.rect_stroke(r, 0.0, egui::Stroke::new(1.0, t.caret), egui::StrokeKind::Inside); }
        else { match c.cursor.shape {
            CursorShape::Beam => painter.rect_filled(Rect::from_min_size(r.min, vec2(1.6, ch)), 0.0, t.caret),
            CursorShape::Underline => painter.rect_filled(Rect::from_min_max(egui::pos2(r.min.x, r.max.y - 2.0), r.max), 0.0, t.caret),
            _ => painter.rect_filled(r, 0.0, t.caret.gamma_multiply(0.55)),
        }; }
        if focused { ui.output_mut(|o| o.ime = Some(egui::output::IMEOutput { purpose: egui::IMEPurpose::Terminal, rect: area, cursor_rect: r, should_interrupt_composition: false })); }
    }
    let above = c.display_offset;
    drop(lock);
    if above > 0 { painter.text(area.right_top(), Align2::RIGHT_TOP, format!("↑ {above}"), FontId::proportional(10.0), t.muted); }
    if term.exited() { painter.text(area.right_bottom(), Align2::RIGHT_BOTTOM, "session ended", FontId::proportional(11.0), t.deleted); }
    ask
}

/// Handles a key or text; returns what is to be sent only once the user agrees,
/// since the program would act on it.
fn input(ui: &Ui, term: &Terminal, e: Event, mode: TermMode) -> Option<String> {
    let send = |s: &[u8]| { let mut l = term.term.lock(); l.scroll_display(Scroll::Bottom); l.selection = None; drop(l); term.write(s); };
    let paste = |s: String| {
        // Control characters are never meant, and could end the bracketed paste early.
        let s: String = s.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')).collect();
        let bracketed = mode.contains(TermMode::BRACKETED_PASTE);
        // From here on this is what is sent. A line break at the end counts too.
        let s = s.replace("\r\n", "\r").replace('\n', "\r");
        if !bracketed && s.contains('\r') { return Some(s); }
        if bracketed { send(format!("\x1b[200~{s}\x1b[201~").as_bytes()) } else { send(s.as_bytes()) }
        None
    };
    let copy = || if let Some(s) = selected(term) { ui.ctx().copy_text(s); };
    let mac = cfg!(target_os = "macos");
    let ctrl = ui.input(|i| i.modifiers.ctrl);
    match e {
        Event::Text(s) if !ui.input(|i| i.modifiers.alt && !i.modifiers.ctrl) => send(s.as_bytes()),
        Event::Text(s) => { let mut v = vec![0x1b]; v.extend(s.as_bytes()); send(&v); }
        Event::Ime(egui::ImeEvent::Commit(s)) => send(s.as_bytes()),
        // Ctrl+C arrives as a request to copy, but in a terminal it interrupts.
        Event::Copy => if mac || !ctrl { copy() } else { send(&[3]) },
        Event::Cut => if !mac { send(&[24]) },
        Event::Paste(s) => return paste(s),
        Event::Key { key: Key::C, pressed: true, modifiers: m, .. } if !mac && m.ctrl && m.shift && !m.alt => copy(),
        // The text follows as an event of its own.
        Event::Key { key: Key::V, pressed: true, modifiers: m, .. } if !mac && m.ctrl && m.shift && !m.alt => ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste),
        Event::Key { key: Key::Insert, pressed: true, modifiers: m, .. } if m.shift && !m.ctrl && !m.alt => ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste),
        Event::Key { key, pressed: true, modifiers: m, .. } => if let Some(b) = encode(key, m, mode) { send(&b) },
        _ => {}
    }
    None
}

fn encode(k: Key, m: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    let code = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.ctrl as u8;
    let app = mode.contains(TermMode::APP_CURSOR);
    let csi = |c: char| if code > 1 { format!("\x1b[1;{code}{c}") } else if app { format!("\x1bO{c}") } else { format!("\x1b[{c}") };
    let tilde = |n: u8| if code > 1 { format!("\x1b[{n};{code}~") } else { format!("\x1b[{n}~") };
    let fkey = |c: char| if code > 1 { format!("\x1b[1;{code}{c}") } else { format!("\x1bO{c}") };
    let s = match k {
        Key::ArrowUp => csi('A'), Key::ArrowDown => csi('B'), Key::ArrowRight => csi('C'), Key::ArrowLeft => csi('D'),
        Key::Home => csi('H'), Key::End => csi('F'),
        Key::PageUp => tilde(5), Key::PageDown => tilde(6), Key::Insert => tilde(2), Key::Delete => tilde(3),
        Key::Enter => if m.alt { "\x1b\r".into() } else { "\r".into() },
        Key::Tab => if m.shift { "\x1b[Z".into() } else { "\t".into() },
        Key::Escape => "\x1b".into(),
        Key::Backspace => if m.ctrl { "\x08".into() } else if m.alt { "\x1b\x7f".into() } else { "\x7f".into() },
        Key::F1 => fkey('P'), Key::F2 => fkey('Q'), Key::F3 => fkey('R'), Key::F4 => fkey('S'),
        Key::F5 => tilde(15), Key::F6 => tilde(17), Key::F7 => tilde(18), Key::F8 => tilde(19), Key::F9 => tilde(20), Key::F10 => tilde(21), Key::F11 => tilde(23), Key::F12 => tilde(24),
        Key::Space if m.ctrl => "\0".into(),
        k if m.ctrl && k.name().len() == 1 => {
            let c = k.name().as_bytes()[0].to_ascii_uppercase();
            if !c.is_ascii_uppercase() { return None; }
            let mut v = if m.alt { vec![0x1b] } else { vec![] };
            v.push(c - b'A' + 1);
            return Some(v);
        }
        Key::OpenBracket if m.ctrl => "\x1b".into(), Key::Backslash if m.ctrl => "\x1c".into(), Key::CloseBracket if m.ctrl => "\x1d".into(),
        _ => return None,
    };
    Some(s.into_bytes())
}

/// Everything a terminal shows, for tests.
#[cfg(test)]
pub fn content(t: &TermTab) -> String {
    let l = t.term.as_ref().unwrap().term.lock();
    l.bounds_to_string(Point::new(l.topmost_line(), Column(0)), Point::new(l.bottommost_line(), l.last_column()))
}

/// Text of a hunk for the gutter popup.
pub fn describe_hunk(h: &git::GutterHunk) -> String { if h.original.is_empty() { "(added lines)".into() } else { h.original.trim_end_matches('\n').into() } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keys_and_escapes() {
        let e = |k, m| encode(k, m, TermMode::empty()).unwrap();
        assert_eq!(e(Key::ArrowUp, Modifiers::NONE), b"\x1b[A");
        assert_eq!(encode(Key::ArrowUp, Modifiers::NONE, TermMode::APP_CURSOR).unwrap(), b"\x1bOA");
        assert_eq!(e(Key::ArrowLeft, Modifiers::CTRL), b"\x1b[1;5D");
        assert_eq!(e(Key::D, Modifiers::CTRL), [4]);
        assert_eq!(encode(Key::D, Modifiers::NONE, TermMode::empty()), None);
        assert_eq!(clean("\x1b[1;31mred\x1b[0m\r\n\x1b]0;t\x07x"), "red\nx");
    }
}
