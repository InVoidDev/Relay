//! Window chrome: menus, tabs, panes and the status bar.

use crate::app::{App, TabKind};
use crate::editor::{self, Decor};
use crate::icons::{self, Icon};
use crate::keys::Cmd;
use crate::theme::Theme;
use egui::{Align, Align2, Button, Color32, FontId, Layout, Panel, Rect, RichText, Sense, Ui, UiBuilder, pos2, vec2};
use relay_core::MachineId;

pub const TAB_H: f32 = 30.0;

pub fn show(a: &mut App, ui: &mut Ui) {
    // Nothing behind a dialog may take the keyboard from it.
    if !a.dialogs.is_empty() { crate::commands::unfocus_editor(a); for t in &mut a.terms { t.focus = false; } }
    let t = a.theme.clone();
    let modal = !a.dialogs.is_empty();
    if ui.input(|i| i.pointer.any_pressed()) || modal { a.term_focus = false; }
    a.web_focus = false;
    let flat = |c: Color32| egui::Frame::new().fill(c);
    Panel::top("menu").frame(flat(t.chrome).inner_margin(egui::Margin::symmetric(6, 2))).show_separator_line(false).show(ui, |ui| menu(a, ui));
    Panel::bottom("status").frame(flat(t.chrome)).exact_size(23.0).show_separator_line(false).show(ui, |ui| status(a, ui, &t));
    // What slides out keeps its content until it is gone, but not the keyboard.
    let mut open = a.ws.layout.sidebar;
    let r = Panel::left("sidebar").frame(flat(t.sidebar)).default_size(a.ws.layout.sidebar_width).size_range(120.0..=600.0).resizable(true).drag_to_open(false).show_collapsible(ui, &mut open, |ui| {
            // The workspace indicators stay at the bottom, whatever the tree does.
            let (tree, strip) = ui.available_rect_before_wrap().split_top_bottom_at_y(ui.max_rect().max.y - crate::rooms::STRIP);
            ui.scope_builder(egui::UiBuilder::new().max_rect(tree), |ui| crate::sidebar::show(a, ui));
            ui.allocate_rect(strip, egui::Sense::hover());
            crate::rooms::dots(a, ui, strip, &t);
        });
    if let Some(r) = r.filter(|_| a.ws.layout.sidebar) { a.ws.layout.sidebar_width = r.response.rect.width().round(); }
    let max = (ui.available_height() - 80.0).max(90.0);
    let mut open = a.ws.layout.terminal;
    let r = Panel::bottom("terminal").frame(flat(t.chrome)).default_size(a.ws.layout.terminal_height).size_range(80.0..=max).resizable(true).drag_to_open(false).show_collapsible(ui, &mut open, |ui| crate::terminal_view::panel(a, ui));
    if !a.ws.layout.terminal { a.term_focus = false; } else if let Some(r) = r { a.ws.layout.terminal_height = r.response.rect.height().round(); }
    let mut open = a.find.is_some() && a.doc_id().is_some();
    let finds = open;
    Panel::bottom("find").frame(flat(t.chrome).inner_margin(6.0)).drag_to_open(false).show_collapsible(ui, &mut open, |ui| if finds { crate::find::bar(a, ui) });
    a.previewed.clear();
    let area = ui.available_rect_before_wrap();
    panes(a, ui, area, &t);
    let shown: Vec<u64> = a.all_tabs().filter(|t| t.preview || a.previewed.contains(&t.id)).map(|t| t.id).collect();
    a.previews.keep(&shown);
    let engine = a.engine.clone();
    a.latex.keep(&engine, &shown);
    crate::palette::show(a);
    crate::dialogs::show(a);
    crate::dialogs::toasts(a);
    // Focus and scrolling requested late in this frame must not wait for the next event.
    if a.panes.iter().any(|p| p.tabs.get(p.active).is_some_and(|t| t.view.want_focus || t.view.reveal.is_some())) || modal == a.dialogs.is_empty() { a.ctx.request_repaint(); }
}

enum Item { Do(Cmd), Line, More(&'static str, &'static [Item]) }

/// Frequent actions come first; families of related ones share a submenu.
const MENUS: &[(&str, &[Item])] = {
    use Cmd::*;
    use Item::{Do, Line, More};
    &[
        ("File", &[
            Do(NewFile), Do(OpenFile), Do(AddFolder), Do(ConnectServer), Line,
            Do(Save), Do(SaveAs), Do(SaveAll), Do(RevertFile), Do(LocalHistory), Do(ToggleReadOnly), Line,
            Do(CloseTab), Do(ReopenTab), Line, Do(Quit),
        ]),
        ("Edit", &[
            Do(Undo), Do(Redo), Line,
            Do(Find), Do(FindNext), Do(FindPrev), Do(Replace), Do(FindInFiles), Line,
            More("Selection", &[Do(SelectAll), Do(SelectWord), Do(SelectAllOccurrences), Line, Do(SelectLine), Do(SelectBrackets), Do(SplitLines), Line, Do(AddCaretUp), Do(AddCaretDown)]),
            More("Lines and Text", &[Do(DuplicateLine), Do(DeleteLine), Do(JoinLines), Do(MoveLineUp), Do(MoveLineDown), Do(SortLines), Line, Do(Indent), Do(Unindent), Line, Do(UpperCase), Do(LowerCase)]),
            More("Folding", &[Do(FoldToggle), Do(FoldAll), Do(UnfoldAll)]), Line,
            Do(ToggleComment), Do(Autocomplete),
        ]),
        ("View", &[
            Do(ToggleSidebar), Do(ToggleTerminal), Do(ToggleMinimap), Do(TogglePreview), Line,
            More("Panes", &[Do(SplitRight), Do(SplitDown), Line, Do(FocusNextPane), Do(FocusPrevPane), Do(MoveToNextPane), Line, Do(ClosePane), Do(SplitClose)]),
            More("Font Size", &[Do(ZoomIn), Do(ZoomOut), Do(ZoomReset)]), Line,
            Do(SetSyntax), Do(Theme),
        ]),
        ("Go", &[
            Do(QuickOpen), Do(GotoSymbol), Do(GotoLine), Do(MatchBracket), Line,
            Do(NextTab), Do(PrevTab), Line, Do(NextChange), Do(PrevChange), Do(ResolveConflict), Line, Do(RevealInSidebar),
        ]),
        ("Workspace", &[
            Do(SwitchWorkspace), Do(NewWorkspace), Do(RenameWorkspace), Do(DeleteWorkspace), Line,
            Do(Servers), Do(ImportSshConfig), Line, Do(Vault), Do(LockVault),
        ]),
        ("Tools", &[
            Do(CommandPalette), Do(NewTerminal), Line,
            Do(Build), Do(BuildSelect), Do(BuildCancel), Do(ToggleBuildOutput), Line,
            More("Git", &[Do(GitDiff), Do(GitRevertFile), Line, Do(GitStage), Do(GitUnstage), Do(GitCommit), Line, Do(GitPull), Do(GitPush), Do(GitCheckout), Do(GitLog)]), Line,
            Do(Settings), Do(KeyBindings), Do(About),
        ]),
    ]
};

fn menu(a: &mut App, ui: &mut Ui) {
    fn items(a: &App, ui: &mut Ui, list: &[Item], go: &mut Option<Cmd>) {
        ui.set_min_width(210.0);
        for i in list {
            match i {
                Item::Line => { ui.separator(); }
                Item::More(name, list) => { ui.menu_button(*name, |ui| items(a, ui, list, go)); }
                Item::Do(c) => if ui.add_enabled(crate::commands::possible(a, *c), Button::new(c.short()).shortcut_text(a.keymap.label(*c))).clicked() { *go = Some(*c); ui.close(); }
            }
        }
    }
    let mut go = None;
    egui::MenuBar::new().ui(ui, |ui| for (name, list) in MENUS { ui.menu_button(*name, |ui| items(a, ui, list, &mut go)); });
    if let Some(c) = go { crate::commands::run(a, c); }
}

// ---- panes --------------------------------------------------------------

fn panes(a: &mut App, ui: &mut Ui, area: Rect, t: &Theme) {
    let n = a.panes.len();
    a.pane_area = crate::panes::area(area);
    let (areas, edges) = a.split.place(a.pane_area);
    ui.painter().rect_filled(area, 0.0, t.border);
    if n > 1 && a.dialogs.is_empty() && a.palette.is_none() && let Some(p) = ui.input(|x| x.pointer.any_pressed().then(|| x.pointer.interact_pos()).flatten()) {
        // The edges belong to no pane, nor do menus lying over one.
        let on_edge = edges.iter().any(|e| edge_rect(e).contains(p)) || ui.ctx().layer_id_at(p).is_some_and(|l| l.order != egui::Order::Background);
        if let Some(i) = areas.iter().position(|r| crate::panes::rect(*r).contains(p)).filter(|i| *i != a.pane && !on_edge) { a.pane = i; a.on_tab_shown(); }
    }
    if let Some(d) = &mut a.drag { (d.target, d.bar) = (None, None); }
    let mut bodies = Vec::new();
    for (i, r) in areas.iter().enumerate() {
        let mut r = crate::panes::rect(*r);
        // One pixel of border shows between panes.
        if r.max.x < area.max.x - 0.5 { r.max.x -= 1.0; }
        if r.max.y < area.max.y - 0.5 { r.max.y -= 1.0; }
        ui.scope_builder(UiBuilder::new().max_rect(r).id_salt(("pane", i)), |ui| { ui.set_clip_rect(r.intersect(ui.clip_rect())); pane(a, ui, i, r, t) });
        let body = Rect::from_min_max(pos2(r.min.x, r.min.y + TAB_H), r.max);
        bodies.push(body);
        if a.drag.is_some() && a.panes.len() == n && let Some(p) = ui.input(|x| x.pointer.latest_pos()) { crate::drag::over_body(a, i, body, p); }
        // A tab or pane was closed: the areas computed above are out of date.
        if a.panes.len() != n { ui.ctx().request_discard("panes changed"); return; }
    }
    crate::drag::finish(a, ui, &bodies, t);
    if a.panes.len() != n { ui.ctx().request_discard("panes changed"); return; }
    for (i, e) in edges.iter().enumerate() {
        let resp = ui.interact(edge_rect(e), egui::Id::unique(("edge", i)), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(if e.rows { egui::CursorIcon::ResizeVertical } else { egui::CursorIcon::ResizeHorizontal });
            ui.painter().rect_filled(edge_rect(e).shrink2(if e.rows { vec2(0.0, 2.0) } else { vec2(2.0, 0.0) }), 0.0, t.accent);
        }
        let d = if e.rows { resp.drag_delta().y } else { resp.drag_delta().x };
        if d != 0.0 { a.split.drag(e, d, crate::panes::MIN); ui.ctx().request_repaint(); }
    }
}

fn edge_rect(e: &relay_core::layout::Edge) -> Rect { crate::panes::rect(e.at).expand2(if e.rows { vec2(0.0, 3.0) } else { vec2(3.0, 0.0) }) }

fn pane(a: &mut App, ui: &mut Ui, i: usize, r: Rect, t: &Theme) {
    let bar = Rect::from_min_size(r.min, vec2(r.width(), TAB_H));
    tabs(a, ui, i, bar, t);
    let body = Rect::from_min_max(pos2(r.min.x, bar.max.y), r.max);
    ui.painter().rect_filled(body, 0.0, t.editor);
    let Some(p) = a.panes.get_mut(i) else { return };
    if p.tabs.is_empty() { return empty(a, ui, body, t); }
    let k = p.active.min(p.tabs.len() - 1);
    p.active = k;
    // The tab is taken out so that its view and the app can both be used.
    let id = p.tabs[k].id;
    let mut view = std::mem::take(&mut p.tabs[k].view);
    let preview = p.tabs[k].preview;
    let mut kind = std::mem::replace(&mut p.tabs[k].kind, TabKind::Doc(0));
    let mut ui = ui.new_child(UiBuilder::new().max_rect(body).id_salt(("tab", id)));
    match &mut kind {
        TabKind::Search(s) => crate::find::show(a, &mut ui, id, s),
        TabKind::Diff(d) => crate::merge_view::show_diff(a, &mut ui, d),
        TabKind::View(v) => crate::viewer::show(a, &mut ui, v, &mut view.want_focus, t),
        TabKind::Doc(d) => {
            let d = *d;
            // The preview comes in from the right in its final size, so that it is drawn only once.
            let k = crate::motion::slide(ui.ctx(), egui::Id::unique(("preview", id)), preview);
            let edge = egui::lerp(body.max.x + 1.0..=body.center().x, k).round();
            let edit = if k > 0.0 { Rect::from_min_max(body.min, pos2(edge - 1.0, body.max.y)) } else { body };
            ui.scope_builder(UiBuilder::new().max_rect(edit), |ui| document(a, ui, id, d, &mut view, t));
            if k > 0.0 {
                a.previewed.push(id);
                let r = Rect::from_min_size(pos2(edge + 1.0, body.min.y), vec2(body.max.x - body.center().x.round() - 1.0, body.height()));
                ui.set_clip_rect(body.intersect(ui.clip_rect()));
                ui.painter().vline(edge, body.y_range(), egui::Stroke::new(2.0, t.border));
                ui.scope_builder(UiBuilder::new().max_rect(r), |ui| crate::preview::show(a, ui, id, d));
            }
        }
    }
    if let Some(x) = a.panes.iter_mut().flat_map(|p| &mut p.tabs).find(|t| t.id == id) {
        view.want_focus |= x.view.want_focus;
        if x.view.reveal.is_some() { view.reveal = x.view.reveal; }
        x.view = view;
        x.kind = kind;
    }
}

fn empty(a: &mut App, ui: &mut Ui, r: Rect, t: &Theme) {
    let c = r.center();
    if r.height() < 220.0 { return; }
    icons::logo(ui.painter(), Rect::from_center_size(c - vec2(0.0, 70.0), vec2(120.0, 96.0)), t.faint, t.faint);
    for (i, k) in [Cmd::QuickOpen, Cmd::AddFolder, Cmd::ConnectServer, Cmd::CommandPalette].into_iter().enumerate() {
        let row = Rect::from_center_size(c + vec2(0.0, 20.0 + i as f32 * 24.0), vec2(300.0, 22.0));
        let e = ui.interact(row, ui.scope_id().with(i), Sense::click());
        let col = t.muted.lerp_to_gamma(t.text, crate::motion::hover(ui.ctx(), e.id, e.hovered()));
        let title = k.short();
        ui.painter().text(row.left_center(), Align2::LEFT_CENTER, title, FontId::proportional(13.0), col);
        ui.painter().text(row.right_center(), Align2::RIGHT_CENTER, a.keymap.label(k), FontId::proportional(12.0), t.faint);
        if e.clicked() { crate::commands::run(a, k); }
    }
}

fn document(a: &mut App, ui: &mut Ui, tab: u64, id: u64, v: &mut editor::View, t: &Theme) {
    if !a.docs.contains_key(&id) { return; }
    if a.docs[&id].merge.is_some() { return crate::merge_view::show(a, ui, id); }
    let focused_pane = a.doc_id_in_focus(tab);
    // A notice explains anything unusual about the document.
    let d = &a.docs[&id].d;
    let loc = d.location.clone();
    let ro = loc.as_ref().is_some_and(|l| a.read_only(l));
    let state = loc.as_ref().map(|l| a.engine.state(&l.machine));
    let name = loc.as_ref().map(|l| a.engine.title(&l.machine)).unwrap_or_default();
    let offline = state.as_ref().is_some_and(|s| !s.online());
    let placeholder = a.is_placeholder(id);
    let notice = if d.conflict.is_some() { Some((format!("This file was also changed on {name}. Nothing has been overwritten."), "Resolve", t.deleted)) }
        else if d.missing { Some((format!("This file no longer exists on {name}. Save to create it again."), "", t.deleted)) }
        else if placeholder { Some((format!("Waiting for {name}."), "Connect", t.modified)) }
        else if offline && d.pending.is_some() { Some((format!("{name} is not connected. Your save is waiting and stays stored here."), "Connect", t.modified)) }
        else if offline { Some((format!("{name} is not connected. You can keep editing."), "Connect", t.modified)) }
        else { None };
    if let Some((text, button, color)) = notice {
        egui::Frame::new().fill(t.raised).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| ui.horizontal(|ui| {
            ui.label(RichText::new(text).color(color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| if !button.is_empty() && ui.small_button(button).clicked() {
                if button == "Resolve" { a.open_merge(id); } else if let Some(l) = &loc { a.connect(&l.machine); }
            });
        }));
    }
    let headers = crate::commands::headers(a, id);
    let settings = &a.settings;
    let finds = a.find.as_ref().filter(|_| focused_pane).map(|f| f.matches.as_slice()).unwrap_or(&[]);
    let doc = a.docs.get_mut(&id).unwrap();
    let o = editor::Options { read_only: ro || placeholder, syntax: &doc.d.syntax, headers: &headers, ..crate::commands::plain_options(t, settings) };
    let deco = Decor { spans: &doc.spans, spans_gen: doc.spans_gen, hunks: &doc.hunks, find: finds, line_bg: None };
    let out = editor::show(ui, egui::Id::unique(("editor", tab)), &mut doc.d.buffer, v, &deco, &o);
    if let Some((i, p)) = out.hunk { a.hunk_popup = Some((id, i, p)); }
    let mut go = None;
    out.response.context_menu(|ui| for c in [Cmd::Undo, Cmd::Redo, Cmd::SelectAll, Cmd::ToggleComment, Cmd::Build, Cmd::GitDiff, Cmd::LocalHistory, Cmd::ToggleReadOnly, Cmd::RevealInSidebar] {
        let title = c.short();
        if ui.add_enabled(c != Cmd::ToggleReadOnly || crate::commands::possible(a, c), Button::new(title).shortcut_text(a.keymap.label(c))).clicked() { go = Some(c); ui.close(); }
    });
    if let Some(c) = go { a.deferred.push(c); }
    if focused_pane { hunk_popup(a, ui, id, t); }
}

fn hunk_popup(a: &mut App, ui: &mut Ui, id: u64, t: &Theme) {
    let Some((d, i, at)) = a.hunk_popup.filter(|h| h.0 == id) else { return };
    let Some(h) = a.docs[&d].hunks.get(i).cloned() else { a.hunk_popup = None; return };
    let mut close = ui.input(|i| i.key_pressed(egui::Key::Escape));
    let mut revert = false;
    let r = egui::Area::new(egui::Id::unique("hunk")).order(egui::Order::Foreground).fixed_pos(at + vec2(12.0, 6.0)).show(ui.ctx(), |ui| {
        egui::Frame::new().fill(t.raised).stroke(egui::Stroke::new(1.0, t.border)).corner_radius(5.0).inner_margin(8.0).show(ui, |ui| {
            ui.set_max_width(620.0);
            ui.label(RichText::new("Last commit").size(11.0).color(t.muted));
            egui::ScrollArea::both().max_height(220.0).show(ui, |ui| ui.add(egui::Label::new(RichText::new(crate::terminal_view::describe_hunk(&h)).monospace().color(t.deleted)).extend()));
            ui.horizontal(|ui| { revert = ui.button("Revert This Change").clicked(); if ui.button("Copy").clicked() { ui.ctx().copy_text(h.original.clone()); close = true; } });
        });
    }).response;
    if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !r.rect.contains(p) && p.distance(at) > 8.0)) { close = true; }
    if revert {
        a.edit(|b| {
            let n = b.lines();
            let start = if h.lines.start < n { b.line_start(h.lines.start) } else { b.len() };
            let end = if h.lines.end < n { b.line_start(h.lines.end) } else { b.len() };
            let mut text = h.original.clone();
            if start == b.len() && start > 0 && b.char_at(start - 1) != Some('\n') { text.insert(0, '\n'); }
            b.edit_keeping_sels(vec![relay_core::buffer::Edit { range: start..end, text }]);
        });
        close = true;
    }
    if close { a.hunk_popup = None; }
}

// ---- tabs ---------------------------------------------------------------

fn tabs(a: &mut App, ui: &mut Ui, pane: usize, bar: Rect, t: &Theme) {
    ui.painter().rect_filled(bar, 0.0, t.chrome);
    let active = a.panes[pane].active;
    let has_preview = a.panes[pane].tabs.get(active).and_then(|x| x.doc()).is_some_and(|d| a.docs.get(&d).is_some_and(|d| crate::preview::supported(&d.d)));
    let many = a.panes.len() > 1;
    let buttons = 58.0 + if has_preview { 26.0 } else { 0.0 } + if many { 24.0 } else { 0.0 };
    let strip = Rect::from_min_max(bar.min, pos2(bar.max.x - buttons, bar.max.y));
    // Equal names are told apart by machine and folder.
    let name = |t: &crate::app::Tab| match &t.kind { TabKind::Doc(d) => a.docs[d].d.title.clone(), TabKind::View(v) => v.location.name().to_owned(), _ => String::new() };
    let hint = |x: &crate::app::Tab, title: &str, l: Option<&relay_core::Location>| {
        let twin = a.panes[pane].tabs.iter().any(|y| y.id != x.id && name(y) == title);
        l.filter(|_| twin).map(|l| if l.machine.is_local() { l.parent().map(|p| p.name().to_owned()).unwrap_or_default() } else { a.engine.title(&l.machine) }).unwrap_or_default()
    };
    let info: Vec<(u64, String, String, bool, String, bool)> = a.panes[pane].tabs.iter().map(|x| match &x.kind {
        TabKind::Doc(d) => {
            let d = &a.docs[d].d;
            (x.id, d.title.clone(), hint(x, &d.title, d.location.as_ref()), d.dirty(), d.location.as_ref().map(|l| a.describe(l)).unwrap_or_default(), x.temporary)
        }
        TabKind::View(v) => (x.id, v.location.name().to_owned(), hint(x, v.location.name(), Some(&v.location)), false, a.describe(&v.location), x.temporary),
        TabKind::Diff(d) => (x.id, format!("↔ {}", d.title), String::new(), false, String::new(), false),
        TabKind::Search(_) => (x.id, "Find in Files".into(), String::new(), false, String::new(), false),
    }).collect();
    let font = FontId::proportional(12.5);
    let mut act: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
    let p = ui.painter().with_clip_rect(strip.intersect(ui.clip_rect()));
    let galleys: Vec<_> = info.iter().map(|i| {
        let mut j = egui::text::LayoutJob::default();
        // Slanted titles are those that the next file looked at will replace.
        j.append(&i.1, 0.0, egui::TextFormat { font_id: font.clone(), color: Color32::PLACEHOLDER, italics: i.5, ..Default::default() });
        if !i.2.is_empty() { j.append(&i.2, 6.0, egui::TextFormat { font_id: FontId::proportional(10.5), color: t.faint, ..Default::default() }); }
        p.layout_job(j)
    }).collect();
    let natural: Vec<f32> = galleys.iter().map(|g| (g.size().x + 46.0).clamp(80.0, 260.0)).collect();
    // Long titles give way first, and none beyond what can still be read; then the bar scrolls.
    let least = |w: f32| w.min(100.0);
    let (total, floor) = (natural.iter().sum::<f32>(), natural.iter().map(|w| least(*w)).sum::<f32>());
    let k = ((total - strip.width()) / (total - floor).max(1.0)).clamp(0.0, 1.0);
    let widths: Vec<f32> = natural.iter().map(|w| w - (w - least(*w)) * k).collect();
    // The wheel moves a bar that is too long; a newly active tab comes into view.
    let (pointer, wheel) = ui.input(|i| (i.pointer.latest_pos(), i.smooth_scroll_delta()));
    let within = pointer.is_some_and(|p| bar.contains(p)) && ui.ctx().layer_id_at(pointer.unwrap()).is_none_or(|l| l.order == egui::Order::Background);
    let max = (widths.iter().sum::<f32>() - strip.width()).max(0.0);
    let id = info.get(active).map_or(0, |i| i.0);
    let p2 = &mut a.panes[pane];
    if within { p2.scroll -= wheel.x + wheel.y; }
    if p2.shown != id {
        p2.shown = id;
        let start: f32 = widths.iter().take(active).sum();
        p2.scroll = p2.scroll.min(start).max(start + widths.get(active).copied().unwrap_or(0.0) - strip.width());
    }
    // A dragged tab leaves the row, and a gap opens where it would go.
    let mut gap = None;
    let others: Vec<f32> = info.iter().zip(&widths).filter(|(i, _)| a.drag.as_ref().is_none_or(|d| d.tab != i.0)).map(|x| *x.1).collect();
    if let (Some(d), Some(p)) = (&mut a.drag, pointer) && bar.expand2(vec2(0.0, 8.0)).contains(p) && d.target.is_none() {
        let edge = 28.0;
        let push = if p.x < strip.min.x + edge { p.x - strip.min.x - edge } else if p.x > strip.max.x - edge { (p.x - strip.max.x + edge).min(edge) } else { 0.0 };
        if push != 0.0 && max > 0.0 { p2.scroll += push * 0.35; ui.ctx().request_repaint(); }
        p2.scroll = p2.scroll.clamp(0.0, max);
        let left = (p.x - d.grab.x).clamp(strip.min.x, (strip.max.x - d.width).max(strip.min.x));
        let at = crate::drag::position(&others, left - strip.min.x + p2.scroll);
        (d.target, d.bar) = (Some(crate::drag::Target::Strip { pane, at }), Some(strip));
        gap = Some((at, d.width));
    }
    p2.scroll = p2.scroll.clamp(0.0, max);
    let dragging = a.drag.as_ref().map(|d| (d.tab, d.serial));
    let mut x = strip.min.x - p2.scroll;
    let mut place = 0;
    for (i, inf) in info.iter().enumerate() {
        if dragging.is_some_and(|d| d.0 == inf.0) { continue; }
        let mut r = Rect::from_min_size(pos2(x, strip.min.y), vec2(widths[i], TAB_H));
        x += widths[i];
        if let Some((_, serial)) = dragging {
            let shift = gap.filter(|g| place >= g.0).map_or(0.0, |g| g.1);
            r = r.translate(vec2(ui.ctx().animate_value_with_time(egui::Id::unique(("shift", serial, inf.0)), shift, 0.09), 0.0));
        }
        place += 1;
        let seen = r.intersect(strip);
        if seen.width() <= 0.0 { continue; }
        let resp = ui.interact(seen, egui::Id::unique(("tab", inf.0)), Sense::click_and_drag());
        let on = i == active;
        let lit = crate::motion::hover(ui.ctx(), resp.id, resp.hovered() || (!on && ui.ctx().read_response(egui::Id::unique(("tabx", inf.0))).is_some_and(|x| x.hovered())));
        let sel = crate::motion::slide(ui.ctx(), resp.id.with("on"), on);
        p.rect_filled(r, 0.0, crate::motion::tint(t.hover, lit).lerp_to_gamma(t.editor, sel));
        if on && a.panes.len() > 1 && a.pane == pane { p.hline(r.x_range(), r.min.y + 1.0, egui::Stroke::new(2.0, t.accent)); }
        if !on { p.vline(r.max.x - 0.5, r.shrink2(vec2(0.0, 8.0)).y_range(), egui::Stroke::new(1.0, t.border)); }
        let col = t.muted.lerp_to_gamma(t.text, sel);
        let g = galleys[i].clone();
        let clip = Rect::from_min_max(r.min + vec2(12.0, 0.0), pos2(r.max.x - 26.0, r.max.y));
        p.with_clip_rect(clip.intersect(strip)).galley(pos2(clip.min.x, r.center().y - g.size().y / 2.0), g, col);
        let c = Rect::from_center_size(pos2(r.max.x - 15.0, r.center().y), vec2(16.0, 16.0));
        let cr = ui.interact(c.intersect(strip), egui::Id::unique(("tabx", inf.0)), Sense::click());
        if inf.3 && !cr.hovered() { icons::paint(&p, c.shrink(3.0), Icon::Dot, t.accent); } else {
            let over = crate::motion::hover(ui.ctx(), cr.id, cr.hovered());
            let k = sel.max(lit).max(over);
            if k > 0.0 { icons::paint(&p, c.shrink(4.0), Icon::Close, crate::motion::tint(t.muted.lerp_to_gamma(t.text, over), k)); }
        }
        if !inf.4.is_empty() { resp.clone().on_hover_text(&inf.4); }
        if cr.clicked() || resp.middle_clicked() { act.push(Box::new(move |a| a.close_tab(pane, i))); }
        else if resp.clicked() { let twice = resp.double_clicked(); act.push(Box::new(move |a| { if twice { a.panes[pane].tabs[i].temporary = false; } a.pane = pane; a.panes[pane].active = i; crate::commands::focus_editor(a); a.on_tab_shown(); })); }
        if resp.drag_started_by(egui::PointerButton::Primary) && a.dialogs.is_empty() && let Some(o) = ui.input(|i| i.pointer.press_origin()) {
            a.drag = Some(crate::drag::Drag { tab: inf.0, serial: a.id(), grab: o - r.min, width: widths[i], title: galleys[i].clone(), dirty: inf.3, target: None, bar: None });
            ui.ctx().request_repaint();
        }
        let n = info.len();
        resp.context_menu(|ui| {
            let mut item = |l: &str, on: bool, f: Box<dyn FnOnce(&mut App)>| if ui.add_enabled(on, Button::new(l)).clicked() { act.push(f); ui.close(); };
            item("Close", true, Box::new(move |a| a.close_tab(pane, i)));
            if info[i].5 { item("Keep Open", true, Box::new(move |a| a.panes[pane].tabs[i].temporary = false)); }
            item("Close Others", n > 1, Box::new(move |a| for k in (0..n).rev().filter(|k| *k != i) { a.close_tab(pane, k) }));
            item("Close to the Right", i + 1 < n, Box::new(move |a| for k in (i + 1..n).rev() { a.close_tab(pane, k) }));
            item("Move to Next Pane", true, Box::new(move |a| { a.pane = pane; a.panes[pane].active = i; crate::commands::run(a, Cmd::MoveToNextPane) }));
            let x = &a.panes[pane].tabs[i];
            let path = x.viewer().map(|v| v.location.clone()).or_else(|| x.doc().and_then(|d| a.docs[&d].d.location.clone()));
            if let Some(l) = path { item("Copy Path", true, Box::new(move |a| a.ctx.copy_text(l.path))); }
        });
    }
    // A double click on the free part creates a file.
    let free = Rect::from_min_max(pos2(x.clamp(strip.min.x, strip.max.x), strip.min.y), strip.max);
    let f = ui.interact(free, ui.scope_id().with("free"), Sense::click());
    if f.double_clicked() { act.push(Box::new(move |a| { a.pane = pane; a.new_file() })); }

    ui.scope_builder(UiBuilder::new().max_rect(Rect::from_min_max(pos2(strip.max.x, bar.min.y), bar.max)).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.add_space(4.0);
        if has_preview {
            let on = a.panes[pane].tabs[active].preview;
            let key = a.keymap.label(Cmd::TogglePreview);
            if icons::toggle(ui, Icon::Eye, on, t.muted, t.accent, &format!("{} ({key})", if on { "Close preview" } else { "Preview beside the source" })).clicked() { act.push(Box::new(move |a| if let Some(x) = a.panes[pane].tabs.get_mut(active) { x.preview ^= true; })); }
        }
        if icons::button(ui, Icon::Plus, t.muted, "New file").clicked() { act.push(Box::new(move |a| { a.pane = pane; a.new_file() })); }
        let list = icons::button(ui, Icon::ChevronDown, t.muted, "Open tabs");
        egui::Popup::menu(&list).show(|ui| egui::ScrollArea::vertical().max_height(420.0).show(ui, |ui| for (i, inf) in info.iter().enumerate() {
            let l = if inf.2.is_empty() { inf.1.clone() } else { format!("{} — {}", inf.1, inf.2) };
            if ui.selectable_label(i == active, l).clicked() { act.push(Box::new(move |a| { a.pane = pane; a.panes[pane].active = i; crate::commands::focus_editor(a); a.on_tab_shown(); })); ui.close(); }
        }));
        if many && icons::button(ui, Icon::Close, t.muted, "Close pane; its tabs move to the pane beside it").clicked() { act.push(Box::new(move |a| a.close_pane(pane))); }
    });
    for f in act { f(a); }
}

// ---- status bar ---------------------------------------------------------

fn status(a: &mut App, ui: &mut Ui, t: &Theme) {
    let font = 11.5;
    let mut act: Vec<Box<dyn FnOnce(&mut App)>> = Vec::new();
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.add_space(5.0);
        let tint = |ui: &Ui, on| t.muted.lerp_to_gamma(t.text, crate::motion::slide(ui.ctx(), ui.next_auto_id().with("on"), on));
        let sidebar = tint(ui, a.ws.layout.sidebar);
        if icons::button(ui, Icon::Sidebar, sidebar, "Toggle explorer").clicked() { act.push(Box::new(|a| crate::commands::run(a, Cmd::ToggleSidebar))); }
        let terminal = tint(ui, a.ws.layout.terminal);
        if icons::button(ui, Icon::Terminal, terminal, "Toggle terminal").clicked() { act.push(Box::new(|a| crate::commands::run(a, Cmd::ToggleTerminal))); }
        let hosts = a.engine.hosts();
        let on: Vec<_> = hosts.iter().filter(|h| a.engine.state(&MachineId(h.id.clone())).online()).collect();
        let s = icons::button(ui, Icon::Server, if on.is_empty() { t.muted } else { t.added }, "");
        if s.clicked() { act.push(Box::new(|a| a.show_servers(None))); }
        s.on_hover_ui(|ui| {
            if on.is_empty() { ui.label("No server connected"); return; }
            egui::Grid::new("metrics").num_columns(6).min_col_width(0.0).spacing([14.0, 4.0]).show(ui, |ui| {
                for h in ["", "", "Latency", "CPU", "RAM", "Disk"] { ui.label(RichText::new(h).size(10.5).color(t.muted)); }
                ui.end_row();
                let pct = |v: Option<f32>| { let c = v.map_or(t.muted, |v| if v > 90.0 { t.deleted } else if v > 75.0 { t.modified } else { t.text }); RichText::new(v.map_or("–".into(), |v| format!("{v:.0}%"))).color(c) };
                for h in on {
                    let m = a.metrics.get(&MachineId(h.id.clone())).cloned().unwrap_or_default();
                    ui.label(RichText::new("●").size(9.0).color(t.added));
                    ui.label(h.title());
                    ui.label(m.latency_ms.map_or("–".into(), |l| format!("{l:.0} ms")));
                    ui.label(pct(m.cpu)); ui.label(pct(m.mem)); ui.label(pct(m.disk));
                    ui.end_row();
                }
            });
        });
        ui.add_space(8.0);
        let text = |s: String| RichText::new(s).size(font).color(t.muted);
        if let Some(d) = a.doc() {
            let b = &d.d.buffer;
            let h = b.main().head;
            let l = b.line_of(h);
            let mut s = format!("Line {}, Column {}", l + 1, h - b.line_start(l) + 1);
            let n: usize = b.sels().iter().map(|s| s.range().len()).sum();
            if b.sels().len() > 1 { s = format!("{} selections", b.sels().len()); }
            if n > 0 { s += &format!(" ({n} selected)"); }
            if ui.add(Button::new(text(s)).frame(false)).clicked() { act.push(Box::new(|a| crate::commands::run(a, Cmd::GotoLine))); }
        }
        if let Some(l) = a.doc().and_then(|d| d.d.location.as_ref()).filter(|l| a.read_only(l)) {
            let server = a.server_read_only(l);
            ui.add_space(8.0);
            let b = ui.add_enabled(!server, Button::new(text("Read-Only".into()).color(t.modified)).frame(false));
            let b = b.on_hover_text("Click to allow changes").on_disabled_hover_text("The whole server is read-only, see SSH Servers");
            if b.clicked() { act.push(Box::new(|a| crate::commands::run(a, Cmd::ToggleReadOnly))); }
        }
        if let Some((s, _)) = &a.status { ui.add_space(8.0); ui.label(text(s.clone())); }
        if a.build.as_ref().is_some_and(|b| b.running) { ui.label(text("Building…".into()).color(t.modified)); }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            ui.add_space(8.0);
            let Some((id, d)) = a.doc_id().zip(a.doc()) else { return };
            let flat = |s: String| Button::new(text(s)).frame(false);
            if let Some((_, r)) = d.d.location.as_ref().and_then(|l| a.repo(l)) {
                let mut s = r.branch.clone();
                if r.ahead > 0 { s += &format!(" ↑{}", r.ahead); }
                if r.behind > 0 { s += &format!(" ↓{}", r.behind); }
                let b = ui.add(flat(s)).on_hover_text("Git");
                egui::Popup::menu(&b).show(|ui| for c in [Cmd::GitDiff, Cmd::GitStage, Cmd::GitCommit, Cmd::GitPull, Cmd::GitPush, Cmd::GitCheckout, Cmd::GitLog] {
                    if ui.button(c.short()).clicked() { act.push(Box::new(move |a| crate::commands::run(a, c))); ui.close(); }
                });
            }
            if ui.add(flat(d.d.syntax.clone())).clicked() { act.push(Box::new(|a| crate::commands::run(a, Cmd::SetSyntax))); }
            let ind = d.d.buffer.indent;
            let i = ui.add(flat(if ind.tabs { format!("Tab Size: {}", ind.width) } else { format!("Spaces: {}", ind.width) }));
            egui::Popup::menu(&i).show(|ui| {
                for tabs in [false, true] {
                    ui.menu_button(if tabs { "Tabs" } else { "Spaces" }, |ui| for w in [2usize, 3, 4, 8] {
                        if ui.selectable_label(ind.tabs == tabs && ind.width == w, w.to_string()).clicked() { act.push(Box::new(move |a| if let Some(d) = a.doc_mut() { d.d.buffer.indent = relay_core::buffer::Indent { width: w, tabs }; })); ui.close(); }
                    });
                }
            });
            let f = d.d.format.clone();
            let e = ui.add(flat(format!("{}{}", f.encoding, if f.bom { " BOM" } else { "" })));
            egui::Popup::menu(&e).show(|ui| {
                ui.menu_button("Reopen with Encoding", |ui| egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| for e in relay_core::text::ENCODINGS {
                    if ui.button(*e).clicked() { act.push(Box::new(move |a| reopen(a, id, e))); ui.close(); }
                }));
                ui.menu_button("Save with Encoding", |ui| egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| for e in relay_core::text::ENCODINGS {
                    if ui.selectable_label(f.encoding == *e, *e).clicked() { act.push(Box::new(move |a| { if a.deny_doc(id) { return; }
                        if let Some(d) = a.docs.get_mut(&id) { d.d.format.encoding = e.to_string(); d.d.buffer.mark_unsaved(); } a.save(id) })); ui.close(); }
                }));
            });
            let l = ui.add(flat(f.eol.label().into())).on_hover_text("Line endings; click to change");
            if l.clicked() { act.push(Box::new(move |a| if a.deny_doc(id) {} else if let Some(d) = a.docs.get_mut(&id) { d.d.format.eol = d.d.format.eol.other(); d.d.buffer.mark_unsaved(); })); }
        });
    });
    for f in act { f(a); }
}

fn reopen(a: &mut App, id: u64, enc: &'static str) {
    let Some(d) = a.docs.get(&id) else { return };
    let Some(l) = d.d.location.clone() else { return };
    if d.d.dirty() { return a.error("Save or revert your changes first"); }
    let (m, limit, p) = (a.engine.machine(&l.machine), a.settings.max_file_mb << 20, l.path.clone());
    a.task(async move { relay_core::sync::load(&*m, &p, limit).await }, move |a, r| {
        match r.map_err(|e| e.to_string()).and_then(|x| relay_core::document::Document::from_loaded(l, x, Some(enc)).map_err(|e| e.to_string())) {
            Ok(new) => if let Some(d) = a.docs.get_mut(&id).filter(|d| !d.d.dirty() && !d.d.saving) {
                d.d.buffer.set_text(&new.base_text.to_string());
                let r = d.d.buffer.revision();
                d.d.buffer.mark_saved(r);
                (d.d.base, d.d.base_text, d.d.format) = (new.base, d.d.buffer.rope().clone(), new.format);
            },
            Err(e) => a.error(e),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_command_is_in_the_menu_once() {
        fn walk(l: &[Item], out: &mut Vec<Cmd>) { for i in l { match i { Item::Do(c) => out.push(*c), Item::More(_, l) => walk(l, out), Item::Line => {} } } }
        let mut found = Vec::new();
        for (_, l) in MENUS { walk(l, &mut found); }
        for c in Cmd::ALL { assert_eq!(found.iter().filter(|x| *x == c).count(), 1, "{c:?}"); }
    }
}
