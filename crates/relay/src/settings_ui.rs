//! Preferences.

use crate::app::App;
use crate::dialogs::{Dialog, columns, footer, heading};
use crate::keys::{self, Cmd};
use egui::{ComboBox, DragValue, Grid, Key, RichText, ScrollArea, TextEdit, Ui};
use relay_core::build::BuildSystem;
use relay_core::settings::{AutoSave, Settings, Snippet};

#[derive(Default)]
pub struct SettingsUi { page: usize, filter: String, recording: Option<Cmd>, fonts: Vec<String>, before: Option<Settings>, exclude: Option<String>, snippets: Vec<(String, usize)>, unfold: Option<String> }

const PAGES: [&str; 8] = ["Appearance", "Editing", "Files", "Workspace & SSH", "Terminal", "Build Systems", "Snippets", "Key Bindings"];

impl App {
    pub fn show_settings(&mut self, keys: bool) {
        self.reload_themes();
        self.dialogs.retain(|d| !matches!(d, Dialog::Settings(_)));
        self.dialogs.push(Dialog::Settings(Box::new(SettingsUi { page: if keys { 7 } else { 0 }, before: Some(self.settings.clone()), ..Default::default() })));
        self.blocking(crate::fonts::monospace_families, |a, f| if let Some(Dialog::Settings(s)) = a.dialogs.iter_mut().find(|d| matches!(d, Dialog::Settings(_))) { s.fonts = f; });
    }
}

/// Writes what was changed.
pub fn leave(a: &mut App, u: &mut SettingsUi) { if u.before.as_ref() != Some(&a.settings) { a.save_settings(); u.before = Some(a.settings.clone()); } }

pub fn show(a: &mut App, ui: &mut Ui, u: &mut SettingsUi) -> bool {
    let t = a.theme.clone();
    heading(ui, "Settings");
    let mut s = a.settings.clone();
    let mut keep = true;
    columns(ui, 430.0, |ui| {
        ui.vertical(|ui| { ui.set_width(130.0); for (i, p) in PAGES.iter().enumerate() { ui.selectable_value(&mut u.page, i, *p); } });
        ui.separator();
        ui.vertical(|ui| {
            ui.set_min_width(550.0);
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| match u.page {
                0 => { themes(a, ui, &mut s); ui.add_space(10.0); grid(ui, |ui| {
                    row(ui, "Editor font", |ui| {
                        let cur = if s.font.is_empty() { "Built-in".to_owned() } else { s.font.clone() };
                        ComboBox::from_id_salt("font").selected_text(cur).width(220.0).show_ui(ui, |ui| { ui.selectable_value(&mut s.font, String::new(), "Built-in"); for f in &u.fonts { ui.selectable_value(&mut s.font, f.clone(), f); } });
                    });
                    row(ui, "Font size", |ui| { ui.add(DragValue::new(&mut s.font_size).range(7.0..=40.0).speed(0.1)); });
                    row(ui, "Line height", |ui| { ui.add(DragValue::new(&mut s.line_height).range(1.0..=3.0).speed(0.01)); });
                    row(ui, "Interface scale", |ui| { ui.add(egui::Slider::new(&mut s.ui_scale, 0.7..=2.0).step_by(0.05).update_while_editing(false)); });
                    for (l, v) in [("Line numbers", &mut s.line_numbers), ("Minimap", &mut s.minimap), ("Highlight current line", &mut s.highlight_line), ("Show whitespace", &mut s.show_whitespace), ("Animations", &mut s.animations)] { row(ui, l, |ui| { ui.checkbox(v, ""); }); }
                    row(ui, "Custom themes", |ui| { ui.label(RichText::new(a.engine.dirs.config.join("themes").display().to_string()).color(t.muted)); });
                }) }
                1 => grid(ui, |ui| {
                    row(ui, "Indentation width", |ui| { ui.add(DragValue::new(&mut s.tab_width).range(1..=16)); });
                    for (l, v) in [("Indent with tabs", &mut s.use_tabs), ("Detect indentation from file", &mut s.detect_indentation), ("Close brackets and quotes", &mut s.auto_pair), ("Suggest words while typing", &mut s.autocomplete)] { row(ui, l, |ui| { ui.checkbox(v, ""); }); }
                }),
                2 => grid(ui, |ui| {
                    row(ui, "Save automatically", |ui| { ComboBox::from_id_salt("auto").selected_text(auto(s.auto_save)).show_ui(ui, |ui| for v in [AutoSave::Off, AutoSave::Delay, AutoSave::FocusChange] { ui.selectable_value(&mut s.auto_save, v, auto(v)); }); });
                    if s.auto_save == AutoSave::Delay { row(ui, "Delay (ms)", |ui| { ui.add(DragValue::new(&mut s.auto_save_delay_ms).range(200..=60_000).speed(20)); }); }
                    row(ui, "Encoding of new files", |ui| { ComboBox::from_id_salt("enc").selected_text(&s.default_encoding).show_ui(ui, |ui| for e in relay_core::text::ENCODINGS { ui.selectable_value(&mut s.default_encoding, e.to_string(), *e); }); });
                    row(ui, "Remove trailing spaces on save", |ui| { ui.checkbox(&mut s.trim_on_save, ""); });
                    row(ui, "End files with a newline", |ui| { ui.checkbox(&mut s.final_newline, ""); });
                    row(ui, "Browser for HTML previews", |ui| { ui.add(TextEdit::singleline(&mut s.preview_browser).hint_text("Found automatically: Chromium, Chrome, Edge, Brave").desired_width(300.0)); });
                    row(ui, "Largest file to open (MB)", |ui| { ui.add(DragValue::new(&mut s.max_file_mb).range(1..=2048)); });
                    row(ui, "Keep earlier versions of saved files", |ui| {
                        ui.checkbox(&mut s.local_history, "").on_hover_text("Local history: replaced versions of files, from servers too, are kept unencrypted on this computer.");
                        if ui.button("Clear Local History…").clicked() {
                            a.confirm("Clear local history?", "All earlier versions of files that Relay keeps on this computer are deleted. The files themselves are not touched. This cannot be undone.", "Clear", |a| {
                                let h = a.history.clone();
                                a.blocking(move || h.wipe(), |a, r| match r { Ok(()) => a.info("Local history cleared"), Err(e) => a.error(format!("Not all of the local history could be deleted: {e}")) });
                            });
                        }
                    });
                    row(ui, "Local history: versions per file", |ui| { ui.add(DragValue::new(&mut s.history_versions).range(1..=1000)); });
                    row(ui, "Local history: days", |ui| { ui.add(DragValue::new(&mut s.history_days).range(1..=3650)); });
                }),
                3 => grid(ui, |ui| {
                    row(ui, "Restore the last session", |ui| { ui.checkbox(&mut s.restore_session, ""); });
                    row(ui, "Reconnect servers at startup", |ui| { ui.checkbox(&mut s.reconnect_at_startup, ""); });
                    row(ui, "Show hidden files", |ui| { ui.checkbox(&mut s.show_hidden, ""); });
                    row(ui, "Skip in search and Quick Open", |ui| {
                        let v = u.exclude.get_or_insert_with(|| s.exclude.join(", "));
                        if ui.add(TextEdit::singleline(v).desired_width(280.0)).changed() { s.exclude = v.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect(); }
                    });
                    row(ui, "Monitor connected servers", |ui| { ui.checkbox(&mut s.monitoring, ""); });
                    row(ui, "Monitoring interval (s)", |ui| { ui.add(DragValue::new(&mut s.monitor_interval_s).range(2..=300)); });
                    row(ui, "Lock vault after idle minutes", |ui| { let mut m = s.autolock(); if ui.add(DragValue::new(&mut m).range(0..=1440)).changed() { s.vault_autolock_minutes = Some(m); } ui.label(RichText::new("0 = never").color(t.muted)); });
                    row(ui, "Open vault with system keychain", |ui| { ui.checkbox(&mut s.vault_keychain, ""); });
                    row(ui, "Permissions given to folders", |ui| { if ui.add_enabled(a.trusts_any(), egui::Button::new("Forget All")).on_hover_text("For previews, LaTeX and the programs of Git repositories. Relay will ask again.").clicked() { a.trust_nothing(); } });
                    row(ui, "Servers and keys", |ui| { if ui.button("SSH Servers…").clicked() { a.show_servers(None); }
                        if ui.button("Vault…").clicked() { a.show_vault(); } });
                }),
                4 => grid(ui, |ui| {
                    row(ui, "Local shell", |ui| { ui.add(TextEdit::singleline(&mut s.terminal_shell).hint_text("Your login shell").desired_width(280.0)); });
                    row(ui, "Font size", |ui| { ui.add(DragValue::new(&mut s.terminal_font_size).range(7.0..=40.0).speed(0.1)); });
                    row(ui, "Scrollback lines", |ui| { ui.add(DragValue::new(&mut s.terminal_scrollback).range(100..=200_000).speed(100)); });
                    row(ui, "Ask before closing a shell", |ui| { ui.checkbox(&mut s.ask_before_closing_shell, "").on_hover_text("Closing a shell ends the programs running in it."); });
                }),
                5 => {
                    ui.label(RichText::new("Commands run on the machine that stores the file. Variables: $file, $file_path, $file_name, $file_base_name, $folder.").color(t.muted));
                    let mut drop = None;
                    for (i, b) in s.build_systems.iter_mut().enumerate() {
                        ui.push_id(i, |ui| egui::Frame::new().fill(t.editor).corner_radius(4.0).inner_margin(8.0).show(ui, |ui| grid(ui, |ui| {
                            row(ui, "Name", |ui| { ui.text_edit_singleline(&mut b.name); if ui.small_button("Remove").clicked() { drop = Some(i); } });
                            row(ui, "Command", |ui| { ui.add(TextEdit::singleline(&mut b.cmd).font(egui::TextStyle::Monospace).desired_width(340.0)); });
                            row(ui, "Folder", |ui| { ui.add(TextEdit::singleline(&mut b.dir).hint_text("File's folder, or the project's").desired_width(340.0)); });
                            row(ui, "Extensions", |ui| { let mut e = b.extensions.join(" "); if ui.add(TextEdit::singleline(&mut e).hint_text("Any").desired_width(340.0)).changed() { b.extensions = e.split(' ').map(String::from).collect(); } });
                            row(ui, "Project file", |ui| { ui.add(TextEdit::singleline(&mut b.marker).hint_text("e.g. Makefile; empty for none").desired_width(340.0)); });
                        })));
                        ui.add_space(5.0);
                    }
                    if let Some(i) = drop { s.build_systems.remove(i); }
                    if ui.button("Add Build System").clicked() { s.build_systems.push(BuildSystem { name: "My build".into(), ..Default::default() }); }
                }
                6 => {
                    ui.label(RichText::new("Type a trigger and choose it from the suggestions. $1, $2 and ${3:text} are stops; $0 is the last one.").color(t.muted));
                    snippets(ui, u, &mut s);
                }
                _ => bindings(a, ui, u, &mut s),
            });
        });
    });
    let changed = s != a.settings;
    if changed { a.settings = s; a.apply_settings(); }
    ui.add_space(8.0);
    footer(ui, |ui| if ui.button("Close").clicked() { keep = false; });
    // Written once, when nothing is being dragged or typed any more.
    if (!keep || !ui.ctx().egui_wants_keyboard_input()) && !ui.input(|i| i.pointer.any_down()) { leave(a, u); }
    keep
}

/// Miniatures of all themes, three in a row; a click applies one.
fn themes(a: &App, ui: &mut Ui, s: &mut Settings) {
    let w = 166.0;
    for row in a.themes.chunks(3) {
        ui.horizontal(|ui| for x in row {
            let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 92.0), egui::Sense::click());
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, a.theme.name == x.name, &x.name));
            let on = a.theme.name == x.name;
            if on || resp.hovered() { ui.painter().rect_filled(r, 5.0, if on { a.theme.selected } else { a.theme.hover }); }
            x.sample(ui.painter(), egui::Rect::from_min_size(r.min + egui::vec2(6.0, 6.0), egui::vec2(w - 12.0, 62.0)));
            ui.painter().text(egui::pos2(r.center().x, r.max.y - 11.0), egui::Align2::CENTER_CENTER, &x.name, egui::FontId::proportional(12.0), if on { a.theme.text } else { a.theme.muted });
            if on { ui.painter().rect_stroke(r, 5.0, egui::Stroke::new(1.0, a.theme.accent), egui::StrokeKind::Inside); }
            if resp.clicked() { s.theme = x.name.clone(); }
        });
    }
}

fn auto(a: AutoSave) -> &'static str { match a { AutoSave::Off => "Never", AutoSave::Delay => "After a pause", AutoSave::FocusChange => "When focus changes" } }
fn grid(ui: &mut Ui, f: impl FnOnce(&mut Ui)) { Grid::new("settings").num_columns(2).spacing([16.0, 9.0]).show(ui, f); }
fn row(ui: &mut Ui, l: &str, f: impl FnOnce(&mut Ui)) { ui.label(l); ui.horizontal(f); ui.end_row(); }

/// Snippets in a folded part for each language. Where they are is decided when
/// a language has been entered, not with every letter of it.
fn snippets(ui: &mut Ui, u: &mut SettingsUi, s: &mut Settings) {
    if u.snippets.len() != s.snippets.len() { u.snippets = by_language(&s.snippets); }
    let (mut drop, mut moved, mut add) = (None, None, None);
    for part in u.snippets.chunk_by(|a, b| a.0 == b.0) {
        let lang = &part[0].0;
        let open = (u.unfold.as_ref() == Some(lang)).then_some(true);
        let title = format!("{} ({})", if lang.is_empty() { "Any language" } else { lang }, part.len());
        egui::CollapsingHeader::new(title).id_salt(("snippets", lang)).open(open).show(ui, |ui| {
            for (_, i) in part {
                let n = &mut s.snippets[*i];
                ui.push_id(i, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(TextEdit::singleline(&mut n.trigger).hint_text("Trigger").desired_width(110.0));
                        if ui.add(TextEdit::singleline(&mut n.syntax).hint_text("Any language").desired_width(130.0)).lost_focus() {
                            // Languages are compared by their exact names.
                            n.syntax = n.syntax.trim().into();
                            if let Some(x) = relay_core::highlight::syntax_names().into_iter().find(|x| x.eq_ignore_ascii_case(&n.syntax)) { n.syntax = x.into(); }
                            if n.syntax != *lang { moved = Some(n.syntax.clone()); }
                        }
                        if ui.small_button("Remove").clicked() { drop = Some(*i); }
                    });
                    ui.add(TextEdit::multiline(&mut n.body).code_editor().desired_rows(2).desired_width(480.0));
                });
                ui.add_space(5.0);
            }
            if ui.small_button("Add").clicked() { add = Some(lang.clone()); }
        });
    }
    ui.add_space(5.0);
    if ui.button("Add Snippet").clicked() { add = Some(String::new()); }
    u.unfold = None;
    if moved.is_some() { u.snippets = by_language(&s.snippets); u.unfold = moved; }
    if let Some(i) = drop { s.snippets.remove(i); u.snippets.clear(); }
    if let Some(l) = add { s.snippets.push(Snippet { syntax: l.clone(), ..Default::default() }); u.unfold = Some(l); }
    if u.unfold.is_some() { ui.ctx().request_repaint(); }
}
/// The language and place of each snippet, sorted by language and trigger.
fn by_language(s: &[Snippet]) -> Vec<(String, usize)> {
    let mut v: Vec<(String, usize)> = s.iter().enumerate().map(|(i, s)| (s.syntax.clone(), i)).collect();
    v.sort_by_key(|(l, i)| (l.to_lowercase(), l.clone(), s[*i].trigger.to_lowercase(), *i));
    v
}

fn bindings(a: &App, ui: &mut Ui, u: &mut SettingsUi, s: &mut Settings) {
    ui.add(TextEdit::singleline(&mut u.filter).hint_text("Filter commands or keys").desired_width(300.0));
    if let Some(c) = u.recording {
        let got = ui.input_mut(|i| {
            let k = i.events.iter().find_map(|e| if let egui::Event::Key { key, pressed: true, modifiers, .. } = e { Some((*key, *modifiers)) } else { None });
            if k.is_some() { i.events.clear(); }
            k
        });
        if let Some((k, m)) = got {
            u.recording = None;
            if k != Key::Escape || m.any() {
                let mut v = String::new();
                if m.command { v += "Mod+"; }
                if cfg!(target_os = "macos") && m.ctrl { v += "Ctrl+"; }
                if m.alt { v += "Alt+"; }
                if m.shift { v += "Shift+"; }
                s.keys.insert(c.name().into(), v + k.name());
            }
        }
    }
    let f = u.filter.to_lowercase();
    let list: Vec<Cmd> = Cmd::ALL.iter().copied().filter(|c| c.title().to_lowercase().contains(&f) || a.keymap.label(*c).to_lowercase().contains(&f)).collect();
    Grid::new("keys").num_columns(3).striped(true).min_col_width(120.0).show(ui, |ui| for c in list {
        ui.label(c.title());
        let l = if u.recording == Some(c) { "Press keys…".into() } else { keys::display(a.keymap.raw(c)) };
        if ui.button(if l.is_empty() { "—" } else { &l }).on_hover_text("Click, then press the new shortcut").clicked() { u.recording = Some(c); }
        ui.horizontal(|ui| {
            if !a.keymap.raw(c).is_empty() && ui.small_button("Clear").clicked() { s.keys.insert(c.name().into(), String::new()); }
            if s.keys.contains_key(c.name()) && ui.small_button("Reset").clicked() { s.keys.remove(c.name()); }
        });
        ui.end_row();
    });
}
