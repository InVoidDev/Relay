//! Modal questions, the machine-aware file browser and notifications.

use crate::app::{Action, App};
use crate::icons::{self, Icon};
use crate::servers::{ServersUi, VaultUi};
use crate::settings_ui::SettingsUi;
use egui::{Align2, FontId, Key, RichText, Sense, TextEdit, vec2};
use relay_core::machine::{Entry, Kind};
use relay_core::ssh::Question;
use relay_core::vault::Secret;
use relay_core::{Location, MachineId, path};
use tokio::sync::oneshot;

pub type Button = (String, Box<dyn FnOnce(&mut App) + Send>);

pub enum Dialog {
    Confirm { title: String, text: String, buttons: Vec<Button> },
    /// The same for what must not be agreed to by accident: Enter does nothing.
    Consent { title: String, text: String, buttons: Vec<Button> },
    Input { title: String, label: String, value: String, before: String, ok: Option<Box<dyn FnOnce(&mut App, String) + Send>>, fresh: bool },
    Ask { host: String, question: Question, answers: Vec<String>, reply: Option<oneshot::Sender<Option<Vec<Secret>>>>, fresh: bool },
    /// A message or question of a previewed page; `value` is there for `prompt`.
    Page { text: String, value: Option<String>, cancel: bool, answer: Option<Box<dyn FnOnce(Option<String>) + Send>>, fresh: bool },
    Browse(Browse),
    Vault(VaultPrompt),
    Servers(Box<ServersUi>),
    VaultManager(Box<VaultUi>),
    Settings(Box<SettingsUi>),
    About,
}

pub struct VaultPrompt { create: bool, a: String, b: String, pub error: String, busy: bool, fresh: bool, pub then: Vec<Action> }
impl VaultPrompt {
    pub fn new(create: bool, then: Action) -> Self { Self { create, a: String::new(), b: String::new(), error: String::new(), busy: false, fresh: true, then: vec![then] } }
}

#[derive(Clone, PartialEq)]
pub enum Purpose {
    File,
    Folder,
    /// A folder to copy something of this name into.
    CopyTo(String),
    Save(String),
}

pub struct Browse {
    purpose: Purpose,
    machine: MachineId,
    dir: String,
    typed: String,
    entries: Result<Vec<Entry>, String>,
    /// Names in the order they were chosen; several only when opening files.
    selected: Vec<String>,
    /// Where a range chosen with Shift begins.
    anchor: Option<String>,
    loading: bool,
    ok: Option<Box<dyn FnOnce(&mut App, Vec<Location>) + Send>>,
}
impl Browse {
    pub fn new(purpose: Purpose, at: Option<Location>, ok: Box<dyn FnOnce(&mut App, Location) + Send>) -> Self {
        Self::many(purpose, at, Box::new(|a, l| if let Some(l) = l.into_iter().next() { ok(a, l) }))
    }
    /// Like `new`, for one or more files.
    pub fn many(purpose: Purpose, at: Option<Location>, ok: Box<dyn FnOnce(&mut App, Vec<Location>) + Send>) -> Self {
        let l = at.unwrap_or_else(|| Location::local(""));
        Self { purpose, machine: l.machine, typed: l.path.clone(), dir: l.path, entries: Ok(vec![]), selected: vec![], anchor: None, loading: false, ok: Some(ok) }
    }
}

impl Dialog {
    pub fn ask(host: String, question: Question, reply: oneshot::Sender<Option<Vec<Secret>>>) -> Self {
        let n = if let Question::Secrets { prompts, .. } | Question::Server { prompts, .. } = &question { prompts.len() } else { 0 };
        Self::Ask { host, question, answers: vec![String::new(); n], reply: Some(reply), fresh: true }
    }
    pub fn is_modal(&self) -> bool { true }
}

impl App {
    pub fn consent(&mut self, title: impl Into<String>, text: impl Into<String>, ok: &str, f: impl FnOnce(&mut App) + Send + 'static) {
        self.dialogs.push(Dialog::Consent { title: title.into(), text: text.into(), buttons: vec![(ok.into(), Box::new(f))] });
    }
    pub fn confirm(&mut self, title: &str, text: impl Into<String>, ok: &str, f: impl FnOnce(&mut App) + Send + 'static) {
        self.dialogs.push(Dialog::Confirm { title: title.into(), text: text.into(), buttons: vec![(ok.into(), Box::new(f))] });
    }
    pub fn input(&mut self, title: &str, label: &str, value: &str, f: impl FnOnce(&mut App, String) + Send + 'static) {
        self.dialogs.push(Dialog::Input { title: title.into(), label: label.into(), value: value.into(), before: value.into(), ok: Some(Box::new(f)), fresh: true });
    }
    pub fn browse_folder(&mut self, at: Option<Location>) {
        self.dialogs.push(Dialog::Browse(Browse::new(Purpose::Folder, at, Box::new(|a, l| a.add_root(l)))));
        self.browse_refresh();
    }
    /// Loads the folder shown by the topmost browser.
    pub fn browse_refresh(&mut self) {
        let Some(Dialog::Browse(b)) = self.dialogs.last_mut() else { return };
        let (id, dir) = (b.machine.clone(), b.dir.clone());
        b.loading = true;
        (b.selected, b.anchor) = (vec![], None);
        if !self.engine.state(&id).online() { b.loading = false; b.entries = Err("Not connected".into()); return; }
        let m = self.engine.machine(&id);
        self.task(async move {
            let dir = if dir.is_empty() { m.home().await? } else { dir };
            let e = m.list(&dir).await?;
            Ok::<_, relay_core::FsError>((dir, e))
        }, move |a, r| {
            let Some(Dialog::Browse(b)) = a.dialogs.iter_mut().rev().find(|d| matches!(d, Dialog::Browse(b) if b.machine == id)) else { return };
            b.loading = false;
            match r { Ok((d, e)) => { b.typed = d.clone(); b.dir = d; b.entries = Ok(e); } Err(e) => b.entries = Err(e.to_string()) }
        });
    }
}

/// Shows the most recent dialog. Returns whether it stays open.
pub fn show(a: &mut App) {
    let Some(mut d) = a.dialogs.pop() else { return };
    let depth = a.dialogs.len();
    let ctx = a.ctx.clone();
    let mut keep = true;
    let wide = matches!(d, Dialog::Servers(_) | Dialog::VaultManager(_) | Dialog::Settings(_));
    let t = a.theme.clone();
    let frame = egui::Frame::new().fill(t.raised).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(8.0).inner_margin(16.0);
    // Escape closes an open list or menu first.
    let popup = egui::Popup::is_any_open(&ctx);
    let outside = egui::Modal::new(egui::Id::unique(("dialog", depth))).frame(frame).backdrop_color(egui::Color32::from_black_alpha(90)).show(&ctx, |ui| {
        ui.set_width(if wide { 720.0 } else if matches!(d, Dialog::Browse(_)) { 520.0 } else { 400.0 });
        keep = body(a, ui, &mut d);
    }).backdrop_response;
    let esc = ctx.input(|i| i.key_pressed(Key::Escape));
    // The second click of a double click that opened the dialog is not meant for it.
    let outside = outside.clicked() && !outside.double_clicked() && !outside.triple_clicked();
    if keep && !popup && (esc || (outside && leaves(a, &d))) { cancel(&mut d); keep = false; }
    if !keep && let Dialog::Settings(s) = &mut d { crate::settings_ui::leave(a, s); }
    // Actions may have opened further dialogs; those belong on top.
    if keep { a.dialogs.insert(depth.min(a.dialogs.len()), d); } else if a.dialogs.is_empty() { crate::commands::focus_editor(a); }
}

/// Whether a click beside a dialog closes it. That happens by accident, so it
/// neither answers what concerns security nor throws away what was typed.
fn leaves(a: &mut App, d: &Dialog) -> bool {
    let unsaved = match d {
        Dialog::Consent { .. } | Dialog::Ask { .. } | Dialog::Page { .. } => return false,
        Dialog::Vault(v) => return !v.busy && v.a.is_empty() && v.b.is_empty(),
        Dialog::Input { value, before, .. } => return value == before,
        Dialog::Servers(s) => s.unsaved(a),
        Dialog::VaultManager(s) => s.unsaved(a),
        Dialog::Confirm { .. } | Dialog::Browse(_) | Dialog::Settings(_) | Dialog::About => false,
    };
    if unsaved {
        let servers = matches!(d, Dialog::Servers(_));
        a.consent("Close without saving?", "What you have entered here is not saved yet.", "Discard", move |a| {
            a.dialogs.retain(|d| if servers { !matches!(d, Dialog::Servers(_)) } else { !matches!(d, Dialog::VaultManager(_)) });
        });
    }
    !unsaved
}

fn cancel(d: &mut Dialog) {
    if let Dialog::Page { answer, .. } = d && let Some(f) = answer.take() { f(None); }
    if let Dialog::Ask { reply, .. } = d && let Some(r) = reply.take() { let _ = r.send(None); }
}

pub fn heading(ui: &mut egui::Ui, s: &str) { ui.label(RichText::new(s).size(15.0).strong()); ui.add_space(6.0); }

/// Side by side parts of a fixed height, so that separators cannot grow the dialog.
pub fn columns(ui: &mut egui::Ui, height: f32, f: impl FnOnce(&mut egui::Ui)) {
    let height = height.min(ui.ctx().content_rect().height() - 130.0).max(120.0);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), height), egui::Layout::left_to_right(egui::Align::Min), f);
}

/// A right-aligned row at the end of a dialog.
pub fn footer<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 26.0), egui::Layout::right_to_left(egui::Align::Center), f).inner
}

/// Right-aligned buttons; returns the index clicked. The last is the default.
fn buttons(ui: &mut egui::Ui, labels: &[&str]) -> Option<usize> { buttons_with(ui, labels, true) }

/// `suggest` marks the last button as the expected choice.
fn buttons_with(ui: &mut egui::Ui, labels: &[&str], suggest: bool) -> Option<usize> {
    let mut hit = None;
    ui.add_space(10.0);
    footer(ui, |ui| {
        for (i, l) in labels.iter().enumerate().rev() {
            let accent = ui.visuals().hyperlink_color;
            let mut b = egui::Button::new(*l).min_size(vec2(76.0, 24.0));
            if suggest && i + 1 == labels.len() { b = b.stroke(egui::Stroke::new(1.0, accent)); }
            if ui.add(b).clicked() { hit = Some(i); }
        }
    });
    hit
}

fn body(a: &mut App, ui: &mut egui::Ui, d: &mut Dialog) -> bool {
    let t = a.theme.clone();
    let enter = ui.input(|i| i.key_pressed(Key::Enter)) && !matches!(d, Dialog::Consent { .. });
    match d {
        Dialog::Confirm { title, text, buttons: b } | Dialog::Consent { title, text, buttons: b } => {
            heading(ui, title);
            egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| ui.label(text.as_str()));
            let mut l = vec!["Cancel"];
            l.extend(b.iter().rev().map(|b| b.0.as_str()));
            match buttons(ui, &l).or(enter.then_some(l.len() - 1)) {
                Some(0) => false,
                Some(i) => { let (_, f) = b.remove(b.len() - i); f(a); false }
                None => true,
            }
        }
        Dialog::Input { title, label, value, ok, fresh, .. } => {
            heading(ui, title);
            let e = ui.add(TextEdit::singleline(value).hint_text(label.clone()).desired_width(f32::INFINITY));
            if std::mem::take(fresh) { e.request_focus(); }
            match buttons(ui, &["Cancel", "OK"]).or(enter.then_some(1)) {
                Some(1) if !value.trim().is_empty() => { ok.take().unwrap()(a, value.trim().to_owned()); false }
                Some(0) => false,
                _ => true,
            }
        }
        Dialog::Page { text, value, cancel, answer, fresh } => {
            // Says who is asking, so that no page can pass for Relay.
            heading(ui, "Message from the previewed page");
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| ui.label(text.as_str()));
            if let Some(v) = value { ui.add_space(6.0); let e = ui.add(TextEdit::singleline(v).desired_width(f32::INFINITY)); if std::mem::take(fresh) { e.request_focus(); } }
            let labels: &[&str] = if *cancel { &["Cancel", "OK"] } else { &["OK"] };
            match buttons(ui, labels).or(enter.then_some(labels.len() - 1)) {
                Some(i) => { let ok = i + 1 == labels.len(); if let Some(f) = answer.take() { f(ok.then(|| value.take().unwrap_or_default())); } false }
                None => true,
            }
        }
        Dialog::Ask { host, question, answers, reply, fresh } => {
            let server = a.engine.title(&MachineId(host.clone()));
            let (labels, ok) = match question {
                Question::HostKey { host, algorithm, fingerprint, weak } => {
                    heading(ui, &format!("Verify the identity of {server}"));
                    ui.label(format!("Relay has not connected to {host} before. Compare this fingerprint with one you obtained from the server's administrator or console:"));
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("{algorithm}\n{fingerprint}")).monospace().color(t.caret));
                    if *weak { ui.add_space(4.0); ui.label(RichText::new("This key is short, and could be forged with enough effort. The server should get a new one.").color(t.deleted)); }
                    // Deliberately not triggered by Enter.
                    (["Cancel", "Trust and Connect"], false)
                }
                Question::Secrets { title, detail, prompts } => {
                    heading(ui, title);
                    if !detail.is_empty() { ui.label(RichText::new(detail.as_str()).color(t.modified)); }
                    for (i, (p, echo)) in prompts.iter().enumerate() {
                        let e = ui.add(TextEdit::singleline(&mut answers[i]).password(!*echo).hint_text(p.trim().to_owned()).desired_width(f32::INFINITY));
                        if i == 0 && std::mem::take(fresh) { e.request_focus(); }
                    }
                    (["Cancel", "Connect"], enter)
                }
                // Everything the server says is set apart, so that it cannot pass for Relay.
                Question::Server { user, says, prompts } => {
                    heading(ui, &format!("Sign in to {server}"));
                    ui.label(RichText::new(format!("The server asks {user}:")).color(t.muted));
                    egui::Frame::new().fill(t.editor).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(4.0).inner_margin(10.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            if !says.is_empty() { ui.label(says.as_str()); }
                            for (i, (p, echo)) in prompts.iter().enumerate() {
                                ui.add_space(4.0);
                                ui.label(p.as_str());
                                let e = ui.add(TextEdit::singleline(&mut answers[i]).password(!*echo).desired_width(f32::INFINITY));
                                if i == 0 && std::mem::take(fresh) { e.request_focus(); }
                            }
                        });
                    });
                    ui.label(RichText::new("Your answers are sent to this server. Never enter the master password of your vault here.").size(11.5).color(t.muted));
                    (["Cancel", "Send"], enter)
                }
            };
            match buttons_with(ui, &labels, !matches!(question, Question::HostKey { .. })).or(ok.then_some(1)) {
                Some(i) => {
                    let v = answers.drain(..).map(Secret::new).collect();
                    if let Some(r) = reply.take() { let _ = r.send((i == 1).then_some(v)); }
                    false
                }
                None => !reply.as_ref().is_none_or(|r| r.is_closed()),
            }
        }
        Dialog::Vault(v) => {
            heading(ui, if v.create { "Create your vault" } else { "Unlock the vault" });
            ui.label(RichText::new(if v.create { "The vault keeps SSH keys and passwords encrypted on this computer. The master password cannot be recovered if you forget it." } else { "Enter the master password to use saved keys and passwords." }).color(t.muted));
            ui.add_space(4.0);
            let e = ui.add_enabled(!v.busy, TextEdit::singleline(&mut v.a).password(true).hint_text("Master password").desired_width(f32::INFINITY));
            if std::mem::take(&mut v.fresh) { e.request_focus(); }
            if v.create { ui.add_enabled(!v.busy, TextEdit::singleline(&mut v.b).password(true).hint_text("Repeat the password").desired_width(f32::INFINITY)); }
            if !v.error.is_empty() { ui.label(RichText::new(&v.error).color(t.deleted)); }
            if v.busy { ui.label(RichText::new("Working…").color(t.muted)); }
            match buttons(ui, &["Cancel", if v.create { "Create Vault" } else { "Unlock" }]).or(enter.then_some(1)) {
                Some(0) => return false,
                Some(1) if !v.busy => {
                    if v.create && v.a.chars().count() < 8 { v.error = "Use at least 8 characters.".into(); return true; }
                    if v.create && v.a != v.b { v.error = "The passwords differ.".into(); return true; }
                    (v.busy, v.error) = (true, String::new());
                    let (vault, p, create, keep) = (a.engine.vault.clone(), Secret::new(std::mem::take(&mut v.a)), v.create, a.settings.vault_keychain);
                    v.b.clear();
                    a.blocking(move || {
                        let mut v = vault.lock().unwrap();
                        let r = if create { v.create(p.expose()) } else { v.unlock(p.expose()) };
                        if r.is_ok() && keep && let Err(e) = v.remember() { log::warn!("{e}"); }
                        r.map_err(|e| e.to_string())
                    }, |a, r| match r {
                        Ok(()) => a.vault_opened(),
                        Err(e) => if let Some(Dialog::Vault(v)) = a.dialogs.iter_mut().find(|d| matches!(d, Dialog::Vault(_))) { (v.busy, v.error, v.fresh) = (false, e, true); },
                    });
                }
                _ => {}
            }
            true
        }
        Dialog::Browse(b) => browse(a, ui, b, enter),
        Dialog::Servers(s) => crate::servers::show(a, ui, s),
        Dialog::VaultManager(s) => crate::servers::show_vault(a, ui, s),
        Dialog::Settings(s) => crate::settings_ui::show(a, ui, s),
        Dialog::About => {
            ui.vertical_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(110.0, 88.0), Sense::hover());
                icons::logo(ui.painter(), r, t.text, t.accent);
                ui.label(RichText::new("Relay").size(22.0).strong());
                ui.label(RichText::new("One editor. Every machine.").color(t.muted));
                ui.label(RichText::new(concat!("Version ", env!("CARGO_PKG_VERSION"))).color(t.faint));
            });
            buttons(ui, &["Close"]).is_none() && !enter
        }
    }
}

fn browse(a: &mut App, ui: &mut egui::Ui, b: &mut Browse, enter: bool) -> bool {
    let t = a.theme.clone();
    let title = match &b.purpose { Purpose::File => "Open Files".into(), Purpose::Folder => "Add Folder to Workspace".into(), Purpose::CopyTo(n) => format!("Copy “{n}” to…"), Purpose::Save(_) => "Save As".to_owned() };
    heading(ui, &title);
    let folder = matches!(b.purpose, Purpose::Folder | Purpose::CopyTo(_));
    let mut path_enter = false;
    let mut refresh = false;
    let mut chosen: Vec<String> = vec![];
    ui.horizontal(|ui| {
        let mut m = b.machine.clone();
        egui::ComboBox::from_id_salt("machine").selected_text(a.engine.title(&m)).width(130.0).show_ui(ui, |ui| {
            ui.selectable_value(&mut m, MachineId::local(), "Local");
            for h in a.engine.hosts() { ui.selectable_value(&mut m, MachineId(h.id.clone()), h.title()); }
        });
        if m != b.machine { b.machine = m; b.dir.clear(); b.typed.clear(); refresh = true; }
        if ui.button("Up").clicked() && let Some(p) = path::parent(&b.dir) { b.dir = p.into(); refresh = true; }
        let e = ui.add(TextEdit::singleline(&mut b.typed).desired_width(f32::INFINITY));
        if e.lost_focus() && enter { path_enter = true; b.dir = path::normalize(&b.typed); refresh = true; }
    });
    let online = a.engine.state(&b.machine).online();
    egui::Frame::new().fill(t.editor).corner_radius(4.0).inner_margin(4.0).show(ui, |ui| {
        ui.set_height(300.0);
        ui.set_width(ui.available_width());
        if !online {
            ui.label(RichText::new(format!("{} is not connected.", a.engine.title(&b.machine))).color(t.muted));
            if ui.button("Connect").clicked() { let id = b.machine.clone(); a.connect(&id); }
            return;
        }
        // The connection may have come up while the dialog was open.
        if matches!(&b.entries, Err(e) if e == "Not connected") { refresh = true; }
        match &b.entries {
            Err(e) => { ui.label(RichText::new(e).color(t.deleted)); }
            Ok(v) => {
                let hidden = a.settings.show_hidden;
                let v: Vec<&Entry> = v.iter().filter(|e| (hidden || !e.name.starts_with('.')) && (!folder || e.kind == Kind::Dir)).collect();
                if v.is_empty() && !b.loading { ui.label(RichText::new("Nothing here").color(t.muted)); }
                ui.spacing_mut().item_spacing.y = 0.0;
                egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, 21.0, v.len(), |ui, rows| for e in &v[rows] {
                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 21.0), Sense::click());
                    if b.selected.contains(&e.name) { ui.painter().rect_filled(r, 3.0, t.selection); } else { crate::motion::glow(ui.ctx(), ui.painter(), r, 3.0, t.hover, resp.id, resp.hovered()); }
                    let dir = e.kind == Kind::Dir;
                    if dir { icons::paint(ui.painter(), egui::Rect::from_center_size(r.left_center() + vec2(12.0, 0.0), vec2(13.0, 13.0)), Icon::Folder, t.accent); }
                    ui.painter().text(r.left_center() + vec2(24.0, 0.0), Align2::LEFT_CENTER, &e.name, FontId::proportional(13.0), t.text);
                    if resp.clicked() {
                        let m = ui.input(|i| i.modifiers);
                        let many = b.purpose == Purpose::File;
                        if many && m.shift && let Some(from) = b.anchor.as_ref().and_then(|n| v.iter().position(|e| e.name == *n)) {
                            let to = v.iter().position(|x| x.name == e.name).unwrap_or(from);
                            b.selected = v[from.min(to)..=from.max(to)].iter().map(|e| e.name.clone()).collect();
                        } else {
                            b.anchor = Some(e.name.clone());
                            if !(many && m.command) { b.selected = vec![e.name.clone()]; }
                            else if let Some(i) = b.selected.iter().position(|n| *n == e.name) { b.selected.remove(i); } else { b.selected.push(e.name.clone()); }
                        }
                        if !dir && let Purpose::Save(n) = &mut b.purpose { *n = e.name.clone(); }
                    }
                    if resp.double_clicked() {
                        if dir { b.dir = path::join(&b.dir, &e.name); refresh = true; }
                        else if b.purpose == Purpose::File { chosen = vec![path::join(&b.dir, &e.name)]; }
                    }
                });
            }
        }
    });
    let mut name_enter = false;
    if let Purpose::Save(n) = &mut b.purpose {
        ui.horizontal(|ui| { ui.label("Name"); name_enter = ui.add(TextEdit::singleline(n).desired_width(f32::INFINITY)).lost_focus() && enter; });
    }
    let ok = match b.purpose { Purpose::File if b.selected.len() > 1 => &format!("Open {} Files", b.selected.len()), Purpose::File => "Open", Purpose::Folder => "Add Folder", Purpose::CopyTo(_) => "Copy Here", Purpose::Save(_) => "Save" };
    match buttons(ui, &["Cancel", ok]).or((name_enter || folder && enter && !path_enter).then_some(1)) {
        Some(0) => return false,
        Some(1) if online && !b.dir.is_empty() => {
            let is_dir = |n: &String| b.entries.as_ref().is_ok_and(|v| v.iter().any(|e| e.name == *n && e.kind == Kind::Dir));
            match (&b.purpose, &b.selected[..]) {
                (Purpose::Folder | Purpose::CopyTo(_), s) => chosen = vec![s.first().map_or(b.dir.clone(), |s| path::join(&b.dir, s))],
                (Purpose::File, [s]) if is_dir(s) => { b.dir = path::join(&b.dir, s); refresh = true; }
                // Folders in a selection of files are left out.
                (Purpose::File, s) => chosen = s.iter().filter(|s| !is_dir(s)).map(|s| path::join(&b.dir, s)).collect(),
                (Purpose::Save(n), _) if path::is_valid_name(n.trim(), b.machine.is_windows()) => chosen = vec![path::join(&b.dir, n.trim())],
                _ => {}
            }
        }
        _ => {}
    }
    if !chosen.is_empty() { b.ok.take().unwrap()(a, chosen.into_iter().map(|p| Location::new(b.machine.clone(), p)).collect()); return false; }
    if refresh && !b.loading {
        b.loading = true;
        // Runs once the dialog is back on the stack.
        a.blocking(|| (), |a, ()| a.browse_refresh());
    }
    true
}

pub fn toasts(a: &mut App) {
    let ctx = a.ctx.clone();
    let t = a.theme.clone();
    let mut dismiss = None;
    let mut cancel = None;
    if a.toasts.is_empty() && a.transfers.is_empty() { return; }
    egui::Area::new(egui::Id::unique("toasts")).order(egui::Order::Foreground).anchor(Align2::RIGHT_BOTTOM, vec2(-12.0, -34.0)).show(&ctx, |ui| {
        ui.set_max_width(380.0);
        let frame = |c| egui::Frame::new().fill(t.raised).stroke(egui::Stroke::new(1.0, c)).corner_radius(5.0).inner_margin(9.0);
        // Most are over before anybody could read this.
        for x in a.transfers.iter().filter(|x| x.since.elapsed().as_millis() > 300) {
            frame(t.border).show(ui, |ui| {
                ui.set_width(340.0);
                ui.horizontal(|ui| { ui.label(&x.label); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if ui.small_button("Cancel").clicked() { cancel = Some(x.id); }); });
                ui.add(egui::ProgressBar::new(x.progress.fraction()).desired_height(5.0).fill(t.accent));
            });
        }
        for (i, x) in a.toasts.iter().enumerate() {
            let k = crate::motion::appear(&ctx, egui::Id::unique(("toast", &x.text)));
            let r = ui.scope(|ui| { ui.multiply_opacity(k); frame(if x.error { t.deleted } else { t.border }).show(ui, |ui| { ui.set_max_width(340.0); ui.label(&x.text) }).response }).inner;
            if r.interact(Sense::click()).clicked() { dismiss = Some(i); }
        }
    });
    if let Some(i) = dismiss { a.toasts.remove(i); }
    if let Some(id) = cancel && let Some(x) = a.transfers.iter().find(|x| x.id == id) { x.progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed); }
}
