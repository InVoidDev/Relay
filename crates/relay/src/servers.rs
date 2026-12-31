//! SSH server manager and vault contents.

use crate::app::App;
use crate::dialogs::{Browse, Dialog, Purpose, columns, footer, heading};
use crate::sidebar::{state_color, state_text};
use egui::{Button, ComboBox, Grid, RichText, ScrollArea, TextEdit, Ui};
use relay_core::MachineId;
use relay_core::ssh::{Auth, ConnState, HostProfile, known_hosts};
use relay_core::vault::{Identity, Secret, generate_ed25519, new_id};

#[derive(Default)]
pub struct ServersUi { edit: Option<HostProfile>, password: String, port: String, error: String, saved: bool }

#[derive(Default)]
pub struct VaultUi { edit: Option<Identity>, key: String, password: String, passphrase: String, new_master: String, error: String }

impl App {
    pub fn show_servers(&mut self, h: Option<HostProfile>) {
        let h = h.or_else(|| self.engine.hosts().into_iter().next());
        self.dialogs.retain(|d| !matches!(d, Dialog::Servers(_)));
        self.dialogs.push(Dialog::Servers(Box::new(ServersUi { port: h.as_ref().map_or(22, |h| h.port).to_string(), edit: h, ..Default::default() })));
    }
    pub fn show_vault(&mut self) { self.with_vault(Box::new(|a| a.dialogs.push(Dialog::VaultManager(Box::default())))); }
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
                        *s = ServersUi { port: h.port.to_string(), edit: Some(h.clone()), ..Default::default() };
                    }
                });
            });
            ui.horizontal(|ui| {
                if ui.button("New").clicked() { *s = ServersUi { port: "22".into(), edit: Some(HostProfile::default()), ..Default::default() }; }
                if ui.button("Import ~/.ssh/config").clicked() { crate::commands::run(a, crate::keys::Cmd::ImportSshConfig); }
            });
        });
        ui.separator();
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            let Some(h) = &mut s.edit else { ui.label(RichText::new("Add a server, or import your SSH configuration.").color(t.muted)); return };
            let known = hosts.iter().any(|x| x.id == h.id);
            let vault_open = a.engine.vault.lock().unwrap().unlocked();
            ScrollArea::vertical().id_salt("form").max_height(340.0).show(ui, |ui| Grid::new("host").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                let field = |ui: &mut Ui, l: &str, v: &mut String, hint: &str| { ui.label(l); ui.add(TextEdit::singleline(v).hint_text(hint.to_owned()).desired_width(300.0)); ui.end_row(); };
                field(ui, "Name", &mut h.name, "Display name");
                field(ui, "Host", &mut h.host, "example.com or 192.0.2.10");
                field(ui, "Port", &mut s.port, "22");
                let me = HostProfile::default().effective_user();
                field(ui, "User", &mut h.user, &me);
                ui.label("Sign in with");
                let label = match &h.auth { Auth::Default => "Automatic", Auth::AskPassword => "Password, ask every time", Auth::SavedPassword => "Password, saved in vault", Auth::KeyFile { .. } => "Private key file", Auth::Identity { .. } => "Vault identity", Auth::Agent => "SSH agent" };
                ComboBox::from_id_salt("auth").selected_text(label).width(300.0).show_ui(ui, |ui| {
                    let d = std::mem::discriminant(&h.auth);
                    for (l, v) in [("Automatic", Auth::Default), ("Password, ask every time", Auth::AskPassword), ("Password, saved in vault", Auth::SavedPassword), ("Private key file", Auth::KeyFile { path: "~/.ssh/id_ed25519".into() }), ("Vault identity", Auth::Identity { id: String::new() }), ("SSH agent", Auth::Agent)] {
                        if ui.selectable_label(d == std::mem::discriminant(&v), l).clicked() && d != std::mem::discriminant(&v) { h.auth = v; }
                    }
                });
                ui.end_row();
                match &mut h.auth {
                    Auth::Default => { ui.label(""); ui.label(RichText::new("Tries the SSH agent, then your default keys, then asks.").color(t.muted)); ui.end_row(); }
                    Auth::KeyFile { path } => { ui.label("Key file"); ui.add(TextEdit::singleline(path).desired_width(300.0)); ui.end_row(); }
                    Auth::SavedPassword | Auth::Identity { .. } if !vault_open => {
                        ui.label("");
                        if ui.button("Unlock vault…").clicked() { a.with_vault(Box::new(|_| {})); }
                        ui.end_row();
                    }
                    Auth::SavedPassword => {
                        let has = a.engine.vault.lock().unwrap().password(&h.id).is_some();
                        ui.label("Password");
                        ui.add(TextEdit::singleline(&mut s.password).password(true).hint_text(if has { "Saved. Type to replace it." } else { "" }).desired_width(300.0));
                        ui.end_row();
                    }
                    Auth::Identity { id } => {
                        ui.label("Identity");
                        let ids: Vec<(String, String)> = a.engine.vault.lock().unwrap().identities().iter().map(|i| (i.id.clone(), i.name.clone())).collect();
                        let cur = ids.iter().find(|i| i.0 == *id).map_or("Choose…", |i| &i.1).to_owned();
                        ui.horizontal(|ui| {
                            ComboBox::from_id_salt("identity").selected_text(cur).width(210.0).show_ui(ui, |ui| for (i, n) in ids { ui.selectable_value(id, i, n); });
                            if ui.button("Manage…").clicked() { a.show_vault(); }
                        });
                        ui.end_row();
                    }
                    _ => {}
                }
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
                    ui.checkbox(&mut h.tmux, "Keep terminals alive with tmux");
                });
                ui.end_row();
            }));
            let id = MachineId(h.id.clone());
            let st = a.engine.state(&id);
            if known { ui.label(RichText::new(state_text(&st)).color(state_color(&t, &st))); }
            if !s.error.is_empty() { ui.label(RichText::new(&s.error).color(t.deleted)); } else if s.saved { ui.label(RichText::new("Saved").color(t.added)); }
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
                    if matches!(&h.auth, Auth::Identity { id } if id.is_empty()) { s.error = "Choose a vault identity.".into(); }
                    if s.error.is_empty() && h.auth == Auth::SavedPassword && !s.password.is_empty() {
                        let p = Secret::new(std::mem::take(&mut s.password));
                        if let Err(e) = a.engine.vault.lock().unwrap().set_password(&h.id, Some(p)) { s.error = e.to_string(); }
                    }
                    if s.error.is_empty() && let Err(e) = a.engine.put_host(h.clone()) { s.error = e.to_string(); }
                    if s.error.is_empty() {
                        s.saved = true;
                        a.ws.member_mut(&id);
                        if connect { a.connect(&id); }
                    }
                }
                if known && ui.add_enabled(!on, Button::new("Forget Host Key")).on_hover_text("Ask to verify the server's identity again").clicked() {
                    match known_hosts::forget(&a.engine.known.own, &h.host, h.port) { Ok(true) => a.note("Host key forgotten"), Ok(false) => a.note("Relay has not stored a key for this host"), Err(e) => s.error = e.to_string() }
                }
                if known && ui.button("Delete…").clicked() {
                    let (id, title) = (h.id.clone(), h.title().to_owned());
                    a.confirm("Delete server?", format!("Remove {title} and its saved password from Relay? Nothing on the server is changed."), "Delete", move |a| {
                        let m = MachineId(id.clone());
                        a.disconnect(&m);
                        a.ws.remove_machine(&m);
                        let _ = a.engine.vault.lock().unwrap().set_password(&id, None);
                        if let Err(e) = a.engine.remove_host(&id) { a.error(e.to_string()); }
                        a.show_servers(None);
                    });
                }
            });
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
            if ui.button("New Identity").clicked() { *s = VaultUi { edit: Some(Identity { id: new_id(), name: "New identity".into(), username: String::new(), password: None, private_key: None, passphrase: None, public_key: String::new() }), ..Default::default() }; }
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
                    ui.add(TextEdit::singleline(&mut s.new_master).password(true).hint_text("New master password").desired_width(240.0));
                    if ui.add_enabled(s.new_master.chars().count() >= 8, Button::new("Change")).clicked() {
                        let (v, p) = (a.engine.vault.clone(), Secret::new(std::mem::take(&mut s.new_master)));
                        a.blocking(move || v.lock().unwrap().change_password(p.expose()).map_err(|e| e.to_string()), |a, r| match r { Ok(()) => a.info("Master password changed"), Err(e) => a.error(e) });
                    }
                });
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
                                a.task(async move { { if m.stat(&l.path).await?.size > 1 << 20 { return Err(relay_core::FsError::TooLarge(1 << 20)); } m.read(&l.path).await } }, |a, r| {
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
