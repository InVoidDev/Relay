//! SSH server manager and vault contents.

use crate::app::App;
use crate::dialogs::{Browse, Dialog, Purpose, columns, footer, heading};
use crate::sidebar::{state_color, state_text};
use egui::{Button, CollapsingHeader, ComboBox, Grid, Label, RichText, ScrollArea, TextEdit, Ui};
use relay_core::MachineId;
use relay_core::ssh::{Auth, ConnState, HostProfile, known_hosts};
use relay_core::vault::{Identity, Secret, generate_ed25519, new_id};

#[derive(Default)]
pub struct ServersUi {
    edit: Option<HostProfile>,
    password: String,
    /// Keep the password in the vault.
    keep: bool,
    /// The private keys in `~/.ssh`.
    keys: Vec<String>,
    port: String,
    error: String,
    saved: bool,
}
impl ServersUi {
    fn select(&mut self, h: Option<HostProfile>) {
        let keep = h.as_ref().is_some_and(|h| h.auth == Auth::SavedPassword);
        *self = Self { port: h.as_ref().map_or(22, |h| h.port).to_string(), edit: h, keep, keys: std::mem::take(&mut self.keys), ..Default::default() };
    }
    fn done(&mut self, r: Result<(), String>) {
        match r { Ok(()) => { self.saved = true; self.password.clear(); } Err(e) => self.error = e }
    }
    /// Whether something was entered that has not been saved.
    pub fn unsaved(&self, a: &App) -> bool {
        let Some(h) = &self.edit else { return false };
        if !self.password.is_empty() { return true; }
        let Some(old) = a.engine.host(&h.id) else { return [&h.host, &h.user, &h.name].iter().any(|s| !s.trim().is_empty()) };
        // Whether a password is kept is known by the checkbox here, and by the kind of sign-in there.
        let kept = old.auth == Auth::SavedPassword;
        let plain = |h: &HostProfile| HostProfile { auth: if h.auth == Auth::SavedPassword { Auth::AskPassword } else { h.auth.clone() }, ..h.clone() };
        let now = plain(h);
        (now.auth == Auth::AskPassword && self.keep != kept) || self.port.trim() != old.port.to_string() || HostProfile { port: old.port, ..now } != plain(&old)
    }
    /// Shows how the first connection turned out to work.
    pub fn learned(&mut self, h: &HostProfile) {
        if let Some(e) = self.edit.as_mut().filter(|e| e.id == h.id && e.auth == Auth::Default) { e.auth = h.auth.clone(); }
    }
}

/// Files in `~/.ssh` that hold a private key, written with `~`.
fn key_files(home: &std::path::Path) -> Vec<String> {
    use std::io::Read;
    let private = |p: &std::path::Path| {
        let mut b = Vec::new();
        p.is_file() && std::fs::File::open(p).and_then(|f| f.take(64).read_to_end(&mut b)).is_ok()
            && String::from_utf8_lossy(&b).lines().next().is_some_and(|l| l.starts_with("-----BEGIN ") && l.contains("PRIVATE KEY"))
    };
    let mut v: Vec<String> = std::fs::read_dir(home.join(".ssh")).into_iter().flatten().flatten().filter(|e| private(&e.path()))
        .map(|e| format!("~/.ssh/{}", e.file_name().to_string_lossy())).collect();
    v.sort();
    v
}

/// Saves a server. The password goes to the vault, which must be open then, or
/// is used for the next connection only. A saved one belongs to its address and
/// user; for another place it has to be entered again.
pub fn store(a: &mut App, mut h: HostProfile, password: Option<Secret>, keep: bool, connect: bool) -> Result<(), String> {
    let old = a.engine.host(&h.id);
    let moved = old.as_ref().is_some_and(|o| o.endpoint() != h.endpoint());
    let had = old.as_ref().is_some_and(|o| o.auth == Auth::SavedPassword);
    let by_password = matches!(h.auth, Auth::AskPassword | Auth::SavedPassword);
    if by_password { h.auth = if keep { Auth::SavedPassword } else { Auth::AskPassword }; }
    let once = {
        let mut v = a.engine.vault.lock().unwrap();
        match (h.auth == Auth::SavedPassword, password) {
            (true, Some(p)) => { v.set_password(&h.id, &h.endpoint(), p).map_err(|e| e.to_string())?; None }
            (true, None) if moved || !had || v.unlocked() && v.password(&h.id, &h.endpoint()).is_none() => return Err(ENTER.into()),
            (true, None) => None,
            // The vault first: were it to fail later, the password would stay unnoticed.
            (false, p) => { if had || v.has_password(&h.id) { v.remove_password(&h.id).map_err(|e| e.to_string())?; } p.filter(|_| by_password) }
        }
    };
    let id = MachineId(h.id.clone());
    a.engine.put_host(h).map_err(|e| e.to_string())?;
    a.engine.password_once(&id.0, once);
    // What was allowed there was allowed to another computer or account.
    if moved { a.distrust(&id); }
    a.recheck_copies(&id);
    a.ws.member_mut(&id);
    if connect { a.join(&id); }
    Ok(())
}
const ENTER: &str = "Enter the password to save. A saved one is only used for the address and user it was entered for.";

fn delete(a: &mut App, id: &str, password: bool) {
    // In this order, what fails leaves everything as it was.
    let r = if password { a.engine.vault.lock().unwrap().remove_password(id).map_err(|e| e.to_string()) } else { Ok(()) };
    if let Err(e) = r.and_then(|()| a.engine.remove_host(id).map_err(|e| e.to_string())) { return a.error(format!("The server was not deleted: {e}")); }
    let m = MachineId(id.into());
    a.disconnect(&m);
    a.ws.remove_machine(&m);
    a.distrust(&m);
    a.show_servers(None);
}

#[derive(Default)]
pub struct VaultUi { edit: Option<Identity>, key: String, password: String, passphrase: String, master: String, new_master: String, error: String }
impl VaultUi {
    /// Whether something was entered that has not been saved.
    pub fn unsaved(&self, a: &App) -> bool {
        if [&self.key, &self.password, &self.passphrase, &self.master, &self.new_master].iter().any(|s| !s.is_empty()) { return true; }
        let Some(i) = &self.edit else { return false };
        let v = a.engine.vault.lock().unwrap();
        // A locked vault shows nothing that could be lost.
        if !v.unlocked() { return false; }
        let (name, user) = v.identity(&i.id).map_or((NEW, ""), |o| (&o.name, &o.username));
        // A new key has no public one until it is saved.
        i.name != name || i.username != user || (i.private_key.is_some() && i.public_key.is_empty())
    }
}
/// What an identity is called until it gets a name.
const NEW: &str = "New identity";

impl App {
    pub fn show_servers(&mut self, h: Option<HostProfile>) {
        let h = h.or_else(|| self.engine.hosts().into_iter().next());
        self.dialogs.retain(|d| !matches!(d, Dialog::Servers(_)));
        let mut s = ServersUi::default();
        s.select(h);
        self.dialogs.push(Dialog::Servers(Box::new(s)));
        self.blocking(|| key_files(&crate::app::dirs_home()), |a, k| if let Some(s) = a.servers_ui() { s.keys = k; });
    }
    pub fn servers_ui(&mut self) -> Option<&mut ServersUi> { self.dialogs.iter_mut().find_map(|d| if let Dialog::Servers(s) = d { Some(&mut **s) } else { None }) }
    pub fn show_vault(&mut self) { self.with_vault(Box::new(|a| a.dialogs.push(Dialog::VaultManager(Box::default())))); }
}

/// Lets the user pick a private key anywhere on this computer.
fn choose_key(a: &mut App) {
    let at = relay_core::Location::local(relay_core::path::from_native(&crate::app::dirs_home().join(".ssh")));
    a.dialogs.push(Dialog::Browse(Browse::new(Purpose::File, Some(at), Box::new(|a, l| {
        if !l.machine.is_local() { return a.error("The key must be a file on this computer"); }
        if let Some(h) = a.servers_ui().and_then(|s| s.edit.as_mut()) { h.auth = Auth::KeyFile { path: l.path }; }
    }))));
    // Hidden files are the point here, whatever the explorer shows.
    a.blocking(|| (), |a, ()| a.browse_refresh());
}

pub fn show(a: &mut App, ui: &mut Ui, s: &mut ServersUi) -> bool {
    let t = a.theme.clone();
    heading(ui, "SSH Servers");
    let mut keep = true;
    let hosts = a.engine.hosts();
    columns(ui, 440.0, |ui| {
        ui.vertical(|ui| {
            ui.set_width(200.0);
            ScrollArea::vertical().id_salt("hosts").min_scrolled_height(330.0).max_height(330.0).auto_shrink([false, false]).show(ui, |ui| for h in &hosts {
                let st = a.engine.state(&MachineId(h.id.clone()));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("●").size(9.0).color(state_color(&t, &st))).on_hover_text(state_text(&st));
                    if ui.selectable_label(s.edit.as_ref().is_some_and(|e| e.id == h.id), h.title()).clicked() {
                        s.select(Some(h.clone()));
                    }
                });
            });
            ui.horizontal(|ui| {
                if ui.button("New").clicked() { s.select(Some(HostProfile { auth: Auth::AskPassword, ..Default::default() })); }
                if ui.button("Import ~/.ssh/config").clicked() { crate::commands::run(a, crate::keys::Cmd::ImportSshConfig); }
            });
        });
        ui.separator();
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            let Some(h) = &mut s.edit else { ui.label(RichText::new("Add a server, or import your SSH configuration.").color(t.muted)); return };
            let known = hosts.iter().any(|x| x.id == h.id);
            let vault_open = a.engine.vault.lock().unwrap().unlocked();
            ScrollArea::vertical().id_salt("form").max_height(340.0).show(ui, |ui| {
            Grid::new("host").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                let field = |ui: &mut Ui, l: &str, v: &mut String, hint: &str| { ui.label(l); ui.add(TextEdit::singleline(v).hint_text(hint.to_owned()).desired_width(300.0)); ui.end_row(); };
                field(ui, "Host", &mut h.host, "example.com or 192.0.2.10");
                let me = HostProfile::default().effective_user();
                field(ui, "User", &mut h.user, &me);
                field(ui, "Port", &mut s.port, "22");
                let like = if h.host.is_empty() { "Optional" } else { &h.host }.to_owned();
                field(ui, "Name", &mut h.name, &like);
                ui.label("Sign in with");
                ui.horizontal(|ui| {
                    let key = || Auth::KeyFile { path: s.keys.first().cloned().unwrap_or_default() };
                    let by_password = matches!(h.auth, Auth::AskPassword | Auth::SavedPassword);
                    if ui.radio(by_password, "Password").clicked() && !by_password { h.auth = Auth::AskPassword; }
                    let by_key = matches!(h.auth, Auth::KeyFile { .. } | Auth::Identity { .. });
                    if ui.radio(by_key, "SSH key").clicked() && !by_key { h.auth = key(); }
                    if ui.radio(h.auth == Auth::Agent, "SSH agent").clicked() { h.auth = Auth::Agent; }
                });
                ui.end_row();
                let note = |ui: &mut Ui, s: &str| { ui.label(""); ui.add(Label::new(RichText::new(s).color(t.muted)).wrap()); ui.end_row(); };
                match &mut h.auth {
                    Auth::Default => note(ui, "Nothing chosen. Relay tries your SSH agent, your keys and a password, and remembers what worked."),
                    Auth::Agent => note(ui, "Uses the keys loaded in the agent running on this computer."),
                    Auth::AskPassword | Auth::SavedPassword => {
                        let had = hosts.iter().any(|x| x.id == h.id && x.auth == Auth::SavedPassword);
                        ui.label("Password");
                        ui.vertical(|ui| {
                            ui.add(TextEdit::singleline(&mut s.password).password(true).hint_text(if s.keep && had { "Saved. Type to replace it." } else if s.keep { "" } else { "Asked for when connecting" }).desired_width(300.0));
                            ui.checkbox(&mut s.keep, "Save password in Vault");
                        });
                        ui.end_row();
                    }
                    Auth::KeyFile { .. } | Auth::Identity { .. } => {
                        ui.label("Key");
                        let ids: Vec<(String, String)> = a.engine.vault.lock().unwrap().identities().iter().filter(|i| i.private_key.is_some() || h.auth == Auth::Identity { id: i.id.clone() }).map(|i| (i.id.clone(), i.name.clone())).collect();
                        let now = match &h.auth {
                            Auth::KeyFile { path } if !path.is_empty() => path.clone(),
                            Auth::Identity { id } if !id.is_empty() => format!("{} (Vault)", ids.iter().find(|i| i.0 == *id).map_or("Key", |i| &i.1)),
                            _ => "Choose…".into(),
                        };
                        ComboBox::from_id_salt("key").selected_text(now).width(300.0).show_ui(ui, |ui| {
                            for k in &s.keys { ui.selectable_value(&mut h.auth, Auth::KeyFile { path: k.clone() }, k); }
                            if ui.selectable_label(false, "Choose a file…").clicked() { choose_key(a); }
                            ui.separator();
                            for (id, n) in ids { ui.selectable_value(&mut h.auth, Auth::Identity { id }, format!("{n} (Vault)")); }
                            if vault_open { if ui.selectable_label(false, "Manage keys in the Vault…").clicked() { a.show_vault(); } }
                            else if ui.selectable_label(false, "Use a key from the Vault…").clicked() { a.with_vault(Box::new(|_| {})); }
                        });
                        ui.end_row();
                        if matches!(h.auth, Auth::KeyFile { .. }) { note(ui, "If the key has a passphrase, Relay asks for it. The Vault can store both."); }
                    }
                }
            });
            ui.add_space(4.0);
            // Open where something in it is set.
            let set = !h.jump.is_empty() || h.read_only || h.no_copies || h.tmux || h.connect_at_startup || !h.auto_reconnect;
            CollapsingHeader::new("Advanced").id_salt(("advanced", &h.id)).default_open(set).show(ui, |ui| Grid::new("more").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                ui.label("Connect through");
                ui.vertical(|ui| {
                    let mut drop = None;
                    for (i, j) in h.jump.iter().enumerate() {
                        let n = hosts.iter().find(|x| x.id == *j).map_or(j.as_str(), |x| x.title());
                        ui.horizontal(|ui| { ui.label(format!("{}. {n}", i + 1)); if ui.small_button("Remove").clicked() { drop = Some(i); } });
                    }
                    if let Some(i) = drop { h.jump.remove(i); }
                    ComboBox::from_id_salt("jump").selected_text(if h.jump.is_empty() { "Directly" } else { "Add another…" }).width(210.0).show_ui(ui, |ui| for x in &hosts {
                        if x.id == h.id || h.jump.contains(&x.id) { continue; }
                        if ui.selectable_label(false, x.title()).clicked() { h.jump.push(x.id.clone()); }
                    });
                });
                ui.end_row();
                ui.label("Options");
                ui.vertical(|ui| {
                    ui.checkbox(&mut h.auto_reconnect, "Reconnect automatically");
                    ui.checkbox(&mut h.connect_at_startup, "Connect when Relay starts");
                    ui.checkbox(&mut h.read_only, "Read-only: Relay never changes files on this server");
                    ui.checkbox(&mut h.no_copies, "Keep no copies of its files on this computer").on_hover_text("No local history, and no recovery of unsaved text after a crash or a restart. Versions kept earlier stay until they expire or you clear the local history in the settings. A file that has to be rewritten in place is still copied here for that moment.");
                    ui.checkbox(&mut h.tmux, "Keep terminals alive with tmux");
                });
                ui.end_row();
            }));
            });
            let id = MachineId(h.id.clone());
            let st = a.engine.state(&id);
            if known { ui.label(RichText::new(state_text(&st)).color(state_color(&t, &st))); }
            if !s.error.is_empty() { ui.label(RichText::new(&s.error).color(t.deleted)); } else if s.saved { ui.label(RichText::new("Saved").color(t.added)); }
            let mut done = None;
            ui.horizontal(|ui| {
                let mut save = ui.button("Save").clicked();
                let on = !matches!(st, ConnState::Offline { .. });
                let connect = if on { if ui.button("Disconnect").clicked() { a.disconnect(&id); } false } else { ui.button("Save and Connect").clicked() };
                save |= connect;
                if save {
                    (s.error, s.saved) = (String::new(), false);
                    match s.port.trim().parse::<u16>() { Ok(p) if p > 0 => h.port = p, _ => s.error = "The port must be a number from 1 to 65535.".into() }
                    h.host = h.host.trim().into();
                    if h.host.is_empty() { s.error = "Enter a host name or address.".into(); }
                    if matches!(&h.auth, Auth::KeyFile { path: x } | Auth::Identity { id: x } if x.is_empty()) { s.error = "Choose an SSH key.".into(); }
                    if s.error.is_empty() {
                        let had = hosts.iter().any(|x| x.id == h.id && x.auth == Auth::SavedPassword);
                        let password = (!s.password.is_empty()).then(|| Secret::new(s.password.clone()));
                        let moved = hosts.iter().any(|x| x.id == h.id && x.endpoint() != h.endpoint());
                        let saves = matches!(h.auth, Auth::AskPassword | Auth::SavedPassword) && s.keep;
                        let vault = if saves { password.is_some() } else { had };
                        if saves && (!had || moved) && password.is_none() { s.error = ENTER.into(); }
                        else if vault && !vault_open {
                            let (h, keep) = (h.clone(), s.keep);
                            a.with_vault(Box::new(move |a| {
                                let r = store(a, h, password, keep, connect);
                                if let Some(s) = a.servers_ui() { s.done(r); } else if let Err(e) = r { a.error(e); }
                            }));
                        } else { done = Some(store(a, h.clone(), password, s.keep, connect)); }
                    }
                }
                if known && ui.add_enabled(!on, Button::new("Forget Host Key")).on_hover_text("Ask to verify the server's identity again").clicked() {
                    match known_hosts::forget(&a.engine.known.own, &h.host, h.port) { Ok(true) => a.note("Host key forgotten"), Ok(false) => a.note("Relay has not stored a key for this host"), Err(e) => s.error = e.to_string() }
                }
                if known && ui.button("Delete…").clicked() {
                    let (id, title) = (h.id.clone(), h.title().to_owned());
                    let saved = a.engine.host(&id).is_some_and(|h| h.auth == Auth::SavedPassword) || a.engine.vault.lock().unwrap().has_password(&id);
                    let i = id.clone();
                    let mut buttons: Vec<crate::dialogs::Button> = vec![("Delete".into(), Box::new(move |a: &mut App| if saved { a.with_vault(Box::new(move |a| delete(a, &i, true))) } else { delete(a, &i, false) }))];
                    // For those who cannot open the vault any more.
                    if saved && !vault_open { buttons.push(("Delete, but Leave the Password in the Vault".into(), Box::new(move |a: &mut App| delete(a, &id, false)))); }
                    a.dialogs.push(Dialog::Confirm { title: "Delete server?".into(), text: format!("Remove {title}{} from Relay? Nothing on the server is changed.", if saved { " and its saved password" } else { "" }), buttons });
                }
            });
            if let Some(r) = done { s.done(r); }
        });
    });
    footer(ui, |ui| { if ui.button("Close").clicked() { keep = false; }
        if ui.button("Vault…").clicked() { a.show_vault(); } });
    keep
}

pub fn show_vault(a: &mut App, ui: &mut Ui, s: &mut VaultUi) -> bool {
    let t = a.theme.clone();
    heading(ui, "Vault");
    if !a.engine.vault.lock().unwrap().unlocked() {
        ui.label("The vault is locked.");
        if ui.button("Unlock…").clicked() { a.with_vault(Box::new(|_| {})); }
        return !footer(ui, |ui| ui.button("Close").clicked());
    }
    let ids: Vec<(String, String)> = a.engine.vault.lock().unwrap().identities().iter().map(|i| (i.id.clone(), i.name.clone())).collect();
    columns(ui, 440.0, |ui| {
        ui.vertical(|ui| {
            ui.set_width(200.0);
            ScrollArea::vertical().id_salt("ids").min_scrolled_height(300.0).max_height(300.0).auto_shrink([false, false]).show(ui, |ui| {
                if ids.is_empty() { ui.label(RichText::new("No identities yet").color(t.muted)); }
                for (id, n) in &ids {
                    if ui.selectable_label(s.edit.as_ref().is_some_and(|e| e.id == *id), n).clicked() {
                        let edit = a.engine.vault.lock().unwrap().identity(id).cloned();
                        *s = VaultUi { edit, ..Default::default() };
                    }
                }
            });
            if ui.button("New Identity").clicked() { *s = VaultUi { edit: Some(Identity { id: new_id(), name: NEW.into(), username: String::new(), password: None, private_key: None, passphrase: None, public_key: String::new() }), ..Default::default() }; }
        });
        ui.separator();
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            let mut drop_edit = false;
            let Some(i) = &mut s.edit else {
                ui.label(RichText::new("An identity is a user name with a key, a password, or both. Several servers can share it.").color(t.muted));
                ui.add_space(16.0);
                ui.label("Change master password");
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut s.master).password(true).hint_text("Current password").desired_width(170.0));
                    ui.add(TextEdit::singleline(&mut s.new_master).password(true).hint_text("New password").desired_width(170.0));
                    if ui.add_enabled(!s.master.is_empty() && s.new_master.chars().count() >= 8, Button::new("Change")).clicked() {
                        let (v, old, new, keep) = (a.engine.vault.clone(), Secret::new(std::mem::take(&mut s.master)), Secret::new(std::mem::take(&mut s.new_master)), a.settings.vault_keychain);
                        a.blocking(move || {
                            let mut v = v.lock().unwrap();
                            v.change_password(old.expose(), new.expose()).map_err(|e| e.to_string())?;
                            // The entry in the keychain opens the vault no longer.
                            let r = if keep { v.remember() } else { v.forget() };
                            if keep && let Err(e) = r { return Ok(Some(format!("The system keychain could not be updated, so Relay will ask for the new password: {e}"))); }
                            Ok(None)
                        }, |a, r: Result<_, String>| match r { Ok(w) => { a.info("Master password changed"); if let Some(w) = w { a.error(w); } } Err(e) => a.error(e) });
                    }
                });
                ui.label(RichText::new("Backups of the vault made before can still be opened with the old password.").size(11.5).color(t.muted));
                return;
            };
            Grid::new("identity").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                ui.label("Name"); ui.add(TextEdit::singleline(&mut i.name).desired_width(320.0)); ui.end_row();
                ui.label("User"); ui.add(TextEdit::singleline(&mut i.username).hint_text("Optional; overrides the server's user").desired_width(320.0)); ui.end_row();
                ui.label("Password"); ui.add(TextEdit::singleline(&mut s.password).password(true).hint_text(if i.password.is_some() { "Saved. Type to replace it." } else { "Optional" }).desired_width(320.0)); ui.end_row();
                ui.label("Private key");
                ui.vertical(|ui| {
                    if i.private_key.is_some() {
                        // `put_identity` derives the public key, so its absence means "not saved yet".
                        let (text, color) = if i.public_key.is_empty() { ("New key, not saved yet", t.modified) } else { ("Stored encrypted in this vault", t.added) };
                        ui.label(RichText::new(text).color(color));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Generate Ed25519").clicked() {
                            let pass = (!s.passphrase.is_empty()).then(|| Secret::new(s.passphrase.clone()));
                            match generate_ed25519(&i.name, pass.as_ref()) { Ok(k) => { i.private_key = Some(k); i.public_key.clear(); s.key.clear(); } Err(e) => s.error = e.to_string() }
                        }
                        if ui.button("Import File…").clicked() {
                            let home = crate::app::dirs_home().join(".ssh");
                            let at = relay_core::Location::local(relay_core::path::from_native(&home));
                            a.dialogs.push(Dialog::Browse(Browse::new(Purpose::File, Some(at), Box::new(|a, l| {
                                let m = a.engine.machine(&l.machine);
                                a.task(async move { { if m.stat(&l.path).await?.size > 1 << 20 { return Err(relay_core::FsError::TooLarge(1 << 20)); } m.read(&l.path, 1 << 20).await } }, |a, r| {
                                    let Some(Dialog::VaultManager(v)) = a.dialogs.iter_mut().find(|d| matches!(d, Dialog::VaultManager(_))) else { return };
                                    match r.map_err(|e| e.to_string()).and_then(|b| String::from_utf8(b).map_err(|_| "That is not a private key.".into())) { Ok(k) => v.key = k, Err(e) => v.error = e }
                                });
                            }))));
                            // Hidden files are the point here, whatever the explorer shows.
                            a.blocking(|| (), |a, ()| a.browse_refresh());
                        }
                    });
                    ui.add(TextEdit::multiline(&mut s.key).password(true).hint_text("…or paste a private key").desired_rows(2).desired_width(320.0));
                });
                ui.end_row();
                ui.label("Passphrase"); ui.add(TextEdit::singleline(&mut s.passphrase).password(true).hint_text(if i.passphrase.is_some() { "Saved. Type to replace it." } else { "If the key has one" }).desired_width(320.0)); ui.end_row();
                if !i.public_key.is_empty() {
                    ui.label("Public key");
                    ui.horizontal(|ui| {
                        let short: String = i.public_key.chars().take(38).collect();
                        ui.label(RichText::new(format!("{short}…")).monospace().size(11.0));
                        if ui.button("Copy").on_hover_text("Add it to ~/.ssh/authorized_keys on the server").clicked() { ui.ctx().copy_text(i.public_key.clone()); }
                    });
                    ui.end_row();
                }
            });
            if !s.error.is_empty() { ui.label(RichText::new(&s.error).color(t.deleted)); }
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    let mut n = i.clone();
                    if !s.key.trim().is_empty() { n.private_key = Some(Secret::new(format!("{}\n", s.key.trim()))); n.public_key.clear(); }
                    if !s.password.is_empty() { n.password = Some(Secret::new(s.password.clone())); }
                    if !s.passphrase.is_empty() { n.passphrase = Some(Secret::new(s.passphrase.clone())); }
                    let r = { let mut v = a.engine.vault.lock().unwrap(); v.put_identity(n.clone()).map(|()| v.identity(&n.id).cloned()) };
                    match r { Ok(e) => { *i = e.unwrap_or(n); s.key.clear(); s.password.clear(); s.passphrase.clear(); s.error.clear(); a.note("Identity saved"); } Err(e) => s.error = e.to_string() }
                    return;
                }
                if ids.iter().any(|x| x.0 == i.id) && ui.button("Delete…").clicked() {
                    let (id, n) = (i.id.clone(), i.name.clone());
                    drop_edit = true;
                    a.confirm("Delete identity?", format!("“{n}” and its private key are removed from the vault for good. Servers using it will no longer be able to sign in."), "Delete", move |a| { let r = a.engine.vault.lock().unwrap().remove_identity(&id); if let Err(e) = r { a.error(e.to_string()) } });
                }
            });
            if drop_edit { s.edit = None; }
        });
    });
    let mut keep = true;
    footer(ui, |ui| {
        if ui.button("Close").clicked() { keep = false; }
        if ui.button("Lock Vault").clicked() { a.engine.vault.lock().unwrap().lock(); keep = false; }
    });
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_private_keys() {
        let d = tempfile::tempdir().unwrap();
        let ssh = d.path().join(".ssh");
        std::fs::create_dir_all(ssh.join("folder")).unwrap();
        let head = |what: &str| format!("-----BEGIN {what} KEY-----\n");
        for (n, t) in [("id_ed25519", head("OPENSSH PRIVATE")), ("old", head("RSA PRIVATE")), ("id_ed25519.pub", "ssh-ed25519 AAAA".into()), ("config", "Host x".into()), ("empty", String::new()), ("other.pem", head("PUBLIC"))] { std::fs::write(ssh.join(n), t).unwrap(); }
        assert_eq!(key_files(d.path()), ["~/.ssh/id_ed25519", "~/.ssh/old"]);
        assert!(key_files(&ssh).is_empty());
    }
}
