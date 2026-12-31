//! HTML previews, which run in a browser of their own (`relay_preview::web`).
//! This is their window: it shows the pictures and passes on what the user does.

use crate::app::{App, DocId};
use crate::dialogs::Dialog;
use egui::{Color32, CursorIcon, Event as Ev, Key, Modifiers, PointerButton, Rect, RichText, Sense, Ui, pos2, vec2};
use relay_core::{Location, path};
use relay_preview::web::{ALT, Ask, Button, CTRL, Choice, Event, Input, META, Page, SHIFT};
use relay_preview::{Fetch, Size};
use std::sync::Arc;

pub struct Web {
    pub page: Page,
    doc: DocId,
    /// Where the page's files are, and the folder it cannot leave.
    path: String,
    root: Location,
    /// The version of the document shown.
    pub loaded: Option<u64>,
    size: Option<Size>,
    frame: Option<egui::TextureHandle>,
    #[cfg(test)]
    pub pixels: Option<egui::ColorImage>,
    /// The page shown instead of the document.
    pub place: Option<String>,
    blocked: Vec<String>,
    /// Files outside of the page's folder that it asked for.
    wanted: Vec<String>,
    list: Option<([f32; 4], Vec<Choice>, usize)>,
    cursor: CursorIcon,
    error: Option<String>,
    /// Mouse buttons pressed on the page and not released yet.
    held: u8,
    /// Seen in this frame, and what the page was told last.
    seen: bool, shown: bool,
    /// When it was hidden, unless its browser was ended since.
    hidden: Option<std::time::Instant>,
}

impl Web {
    /// Tells the page whether anyone sees it.
    pub fn pace(&mut self) { let seen = std::mem::take(&mut self.seen); if seen != self.shown { self.shown = seen; self.hidden = (!seen).then(std::time::Instant::now); self.page.show(seen); } }
}

pub fn show(a: &mut App, ui: &mut Ui, tab: u64, doc: DocId) {
    let t = a.theme.clone();
    let Some(d) = a.docs.get(&doc) else { return };
    let at = d.d.location.clone();
    let l = at.clone().unwrap_or_else(|| Location::local("/nowhere/file.html"));
    if a.previews.web.get(&tab).is_none_or(|w| w.doc != doc || w.path != l.path || w.root.machine != l.machine) {
        let root = a.ws.root_of(&l).filter(|r| l.is_within(r)).or_else(|| l.parent()).unwrap_or_else(|| l.clone());
        let near = l.parent().unwrap_or_else(|| l.clone());
        let ask = a.poster();
        let wanted = move |p: String| ask(Box::new(move |a: &mut App| if let Some(w) = a.previews.web.get_mut(&tab) && w.wanted.len() < 50 && !w.wanted.contains(&p) { w.wanted.push(p); }));
        let all = a.trusts("page", &root, &[]);
        let fetch = if at.is_some() { crate::preview::page_fetcher(a.engine.machine(&l.machine), root.path.clone(), near.path, all, a.engine.rt.handle().clone(), wanted) } else { Arc::new(|_: String, r: relay_preview::Reply| r(None)) as Fetch };
        let post = a.poster();
        let page = Page::new(a.settings.preview_browser.clone(), fetch, move |e| post(Box::new(move |a: &mut App| on_event(a, tab, e))));
        a.previews.web.insert(tab, Web { page, doc, path: l.path.clone(), root, loaded: None, size: None, frame: None, #[cfg(test)] pixels: None, place: None, blocked: vec![], wanted: vec![], list: None, cursor: CursorIcon::Default, error: None, held: 0, seen: true, shown: true, hidden: None });
    }
    let (version, text) = { let b = &a.docs[&doc].d.buffer; (b.version, (a.previews.web[&tab].loaded != Some(b.version)).then(|| b.text())) };
    let w = a.previews.web.get_mut(&tab).unwrap();
    w.seen = true;
    let mut full = ui.available_rect_before_wrap();
    let mut go = None;
    let mut allow = false;
    if w.place.is_some() || !w.blocked.is_empty() || !w.wanted.is_empty() {
        let (top, rest) = full.split_top_bottom_at_y(full.min.y + 24.0);
        full = rest;
        ui.painter().rect_filled(top, 0.0, t.chrome);
        crate::viewer::bar(ui, top, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if let Some(p) = &w.place {
                if ui.link(RichText::new(format!("Back to {}", path::name(&w.path))).size(11.5)).clicked() { w.page.home(); }
                ui.label(RichText::new(p).size(11.5).color(t.muted));
                if ui.link(RichText::new("Open source").size(11.5)).clicked() { go = Some(Location::new(w.root.machine.clone(), path::join(&w.root.path, p))); }
            }
            if !w.wanted.is_empty() {
                let list = w.wanted.iter().map(|p| path::relative(p, &w.root.path)).collect::<Vec<_>>().join(", ");
                let all = format!("Lets pages in {} read everything there except hidden files and keys. Only for pages you trust.", w.root.path);
                if ui.link(RichText::new("Allow").size(11.5)).on_hover_text(all).clicked() { allow = true; }
                ui.add(egui::Label::new(RichText::new(format!("Not loaded, as it is outside of the page's folder: {list}")).size(11.5).color(t.modified)).truncate()).on_hover_text(list);
            }
            if !w.blocked.is_empty() {
                let list = w.blocked.join(", ");
                ui.add(egui::Label::new(RichText::new(format!("Not loaded, as previews have no network access: {list}")).size(11.5).color(t.modified)).truncate()).on_hover_text(list);
            }
        });
    }
    if allow {
        // The page starts anew, with more to read.
        let root = w.root.clone();
        a.previews.web.remove(&tab);
        a.trust("page", root, vec![]);
        ui.ctx().request_repaint();
        return;
    }
    let r = ui.interact(full, egui::Id::unique(("web", tab)), Sense::click_and_drag());
    ui.painter().rect_filled(full, 0.0, Color32::WHITE);
    let scale = ui.ctx().pixels_per_point();
    let size = Size { width: (full.width() * scale) as u32, height: (full.height() * scale) as u32, scale };
    if w.size != Some(size) && size.width > 0 && size.height > 0 { w.page.resize(size); w.size = Some(size); }
    if let Some(s) = text { w.page.load(s, &w.root.path, &w.path); w.loaded = Some(version); w.error = None; }
    if let Some(e) = w.error.clone() {
        ui.scope_builder(egui::UiBuilder::new().max_rect(Rect::from_center_size(full.center(), vec2(full.width().min(420.0), 60.0))).layout(egui::Layout::top_down(egui::Align::Center)), |ui| {
            ui.label(RichText::new(e).color(Color32::from_gray(60)));
            if ui.button("Run Again").clicked() { w.error = None; w.page.restart(); }
        });
        return open(a, go);
    }
    if let Some(f) = &w.frame {
        ui.painter().with_clip_rect(full).image(f.id(), Rect::from_min_size(full.min, f.resolution_vec2() / scale), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
    }

    let modal = !a.dialogs.is_empty();
    let listed = w.list.is_some();
    let over = r.contains_pointer() && !modal && !listed;
    let (events, modifiers, wheel, pointer) = ui.input(|i| (i.events.clone(), i.modifiers, i.smooth_scroll_delta(), i.pointer.latest_pos()));
    if over && ui.input(|i| i.pointer.any_pressed()) { r.request_focus(); a.pane = a.panes.iter().position(|p| p.tabs.iter().any(|x| x.id == tab)).unwrap_or(a.pane); }
    let focus = ui.memory(|m| m.has_focus(r.id)) && !modal && a.palette.is_none();
    let w = a.previews.web.get_mut(&tab).unwrap();
    let at = |p: egui::Pos2| (p.x - full.min.x, p.y - full.min.y);
    if over { ui.ctx().set_cursor_icon(w.cursor); }
    // Only the last of several movements matters.
    let mut moved = None;
    let mut keys = events.into_iter().peekable();
    while let Some(e) = keys.next() {
        match e {
            Ev::PointerMoved(p) if over || w.held != 0 => moved = Some(p),
            Ev::PointerButton { pos, button, pressed, modifiers } => {
                let (b, bit) = match button { PointerButton::Primary => (Button::Left, 1), PointerButton::Secondary => (Button::Right, 2), PointerButton::Middle => (Button::Middle, 4), _ => continue };
                if if pressed { !over || !full.contains(pos) } else { w.held & bit == 0 } { continue; }
                w.held = if pressed { w.held | bit } else { w.held & !bit };
                let ((x, y), mods) = (at(pos), mods(modifiers));
                moved = None;
                w.page.input(Input::Move { x, y, mods });
                w.page.input(Input::Button { x, y, button: b, down: pressed, mods });
            }
            _ if !focus => {}
            Ev::Copy => w.page.copy(false),
            Ev::Cut => w.page.copy(true),
            Ev::Paste(s) => w.page.input(Input::Text(s)),
            Ev::Ime(egui::ImeEvent::Commit(s)) => w.page.input(Input::Text(s)),
            Ev::Key { key, physical_key, pressed, repeat, modifiers: m, .. } => {
                if cfg!(target_os = "macos") && m.mac_cmd {
                    let i = match (key, m.shift) { (Key::A, _) => Input::SelectAll, (Key::Z, false) => Input::Undo, (Key::Z, true) => Input::Redo, _ => continue };
                    if pressed { w.page.input(i); }
                    continue;
                }
                // The character typed, if any, comes as the next event.
                let typed = if pressed { keys.next_if(|e| matches!(e, Ev::Text(_))) } else { None };
                let text = match (typed, key) { (Some(Ev::Text(s)), _) => Some(s), (_, Key::Enter) if pressed && !m.ctrl => Some("\r".into()), _ => None };
                w.page.input(press(key, physical_key.unwrap_or(key), pressed, repeat, text, m));
            }
            Ev::Text(s) => {
                // Composed characters have no key of their own.
                let one = s.chars().count() == 1;
                if !one { w.page.input(Input::Text(s)); continue; }
                for down in [true, false] { w.page.input(Input::Key { down, repeat: false, key: s.clone(), code: String::new(), number: 0, text: down.then(|| s.clone()), mods: mods(modifiers) }); }
            }
            _ => {}
        }
    }
    if let Some(p) = moved { let (x, y) = at(p); w.page.input(Input::Move { x, y, mods: mods(modifiers) }); }
    if over && wheel != egui::Vec2::ZERO && let Some(p) = pointer { let (x, y) = at(p); w.page.input(Input::Wheel { x, y, dx: -wheel.x, dy: -wheel.y, mods: mods(modifiers) }); }

    if let Some((rect, options, selected)) = &w.list {
        let anchor = Rect::from_min_size(full.min + vec2(rect[0], rect[1]), vec2(rect[2], rect[3])).intersect(full);
        let (mut stays, mut pick) = (true, None);
        egui::Popup::new(r.id.with("list"), ui.ctx().clone(), anchor, ui.layer_id()).open_bool(&mut stays).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_min_width(anchor.width());
            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| for (i, o) in options.iter().enumerate() {
                if ui.add_enabled(o.enabled, egui::Button::selectable(i == *selected, o.label.as_str()).min_size(vec2(anchor.width(), 0.0))).clicked() { pick = Some(i); }
            });
        });
        if pick.is_some() || !stays { w.page.choose(pick); w.list = None; }
    }
    if focus {
        ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        a.web_focus = true;
        crate::commands::unfocus_editor(a);
    }
    open(a, go);
}

/// Each browser takes hundreds of megabytes: of the pages in hidden tabs, only
/// those seen last stay ready.
pub fn rest_old(webs: &mut std::collections::HashMap<u64, Web>) {
    let mut v: Vec<_> = webs.values_mut().filter(|w| w.hidden.is_some()).collect();
    v.sort_by_key(|w| std::cmp::Reverse(w.hidden));
    for w in v.into_iter().skip(READY) { w.hidden = None; w.page.rest(); }
}
const READY: usize = 2;

fn open(a: &mut App, l: Option<Location>) { if let Some(l) = l { a.open(l); } }

fn mods(m: Modifiers) -> u8 { m.alt as u8 * ALT + m.ctrl as u8 * CTRL + m.mac_cmd as u8 * META + m.shift as u8 * SHIFT }

/// A key as browsers describe it.
fn press(key: Key, physical: Key, down: bool, repeat: bool, text: Option<String>, m: Modifiers) -> Input {
    let name = key.name();
    let letter = name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic();
    let shown = match key {
        _ if text.is_some() && key != Key::Enter => text.clone().unwrap(),
        Key::ArrowDown => "ArrowDown".into(), Key::ArrowUp => "ArrowUp".into(), Key::ArrowLeft => "ArrowLeft".into(), Key::ArrowRight => "ArrowRight".into(),
        Key::Space => " ".into(),
        Key::ShiftLeft | Key::ShiftRight => "Shift".into(), Key::ControlLeft | Key::ControlRight => "Control".into(), Key::AltLeft | Key::AltRight => "Alt".into(), Key::SuperLeft | Key::SuperRight => "Meta".into(),
        _ if letter && !m.shift => name.to_ascii_lowercase(),
        _ if key.symbol_or_name().chars().count() == 1 && !letter => key.symbol_or_name().into(),
        k => format!("{k:?}").trim_start_matches("Num").into(),
    };
    let p = format!("{physical:?}");
    let code = match physical {
        _ if physical.name().len() == 1 && physical.name().as_bytes()[0].is_ascii_alphabetic() => format!("Key{}", physical.name()),
        _ if p.len() == 4 && p.starts_with("Num") => format!("Digit{}", &p[3..]),
        Key::OpenBracket => "BracketLeft".into(), Key::CloseBracket => "BracketRight".into(), Key::Backtick => "Backquote".into(), Key::Equals => "Equal".into(),
        Key::SuperLeft => "MetaLeft".into(), Key::SuperRight => "MetaRight".into(),
        _ => p,
    };
    let number = match key {
        Key::Backspace => 8, Key::Tab => 9, Key::Enter => 13, Key::ShiftLeft | Key::ShiftRight => 16, Key::ControlLeft | Key::ControlRight => 17, Key::AltLeft | Key::AltRight => 18,
        Key::Escape => 27, Key::Space => 32, Key::PageUp => 33, Key::PageDown => 34, Key::End => 35, Key::Home => 36,
        Key::ArrowLeft => 37, Key::ArrowUp => 38, Key::ArrowRight => 39, Key::ArrowDown => 40, Key::Insert => 45, Key::Delete => 46,
        Key::Semicolon | Key::Colon => 186, Key::Equals | Key::Plus => 187, Key::Comma => 188, Key::Minus => 189, Key::Period => 190, Key::Slash | Key::Questionmark => 191, Key::Backtick => 192,
        Key::OpenBracket | Key::OpenCurlyBracket => 219, Key::Backslash | Key::Pipe => 220, Key::CloseBracket | Key::CloseCurlyBracket => 221, Key::Quote => 222,
        _ if letter => name.as_bytes()[0] as u32,
        _ => { let k = format!("{key:?}"); k.strip_prefix("Num").and_then(|n| n.parse::<u32>().ok()).map(|n| 48 + n).or_else(|| k.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()).map(|n| 111 + n)).unwrap_or(0) }
    };
    Input::Key { down, repeat, key: shown, code, number, text, mods: mods(m) }
}

fn on_event(a: &mut App, tab: u64, e: Event) {
    let ctx = a.ctx.clone();
    let Some(w) = a.previews.web.get_mut(&tab) else { return };
    match e {
        Event::Frame { width, height, rgba } => {
            let img = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
            #[cfg(test)]
            { w.pixels = Some(img.clone()); }
            match &mut w.frame { Some(f) => f.set(img, Default::default()), None => w.frame = Some(ctx.load_texture("page", img, Default::default())) }
        }
        Event::Place(p) => (w.place, w.list) = (p, None),
        Event::Blocked(b) => w.blocked = b,
        Event::Cursor(c) => w.cursor = cursor(&c),
        Event::Choose { rect, options, selected } => w.list = Some((rect, options, selected)),
        Event::Copied(s) => ctx.copy_text(s),
        Event::Ask { kind, text, value } => {
            let answer = w.page.answer();
            a.dialogs.push(Dialog::Page { text, value: (kind == Ask::Prompt).then_some(value), cancel: kind != Ask::Alert, answer: Some(Box::new(answer)), fresh: true });
        }
        Event::Link(u) => {
            // The address may carry data out: the user must see where it goes and what it says.
            let shown = if u.chars().count() > 600 { format!("{}…\n\n({} characters)", u.chars().take(600).collect::<String>(), u.chars().count()) } else { u.clone() };
            a.confirm("Open link?", format!("The previewed page leads to this address. Open it in your browser?\n\n{shown}"), "Open", move |a| a.ctx.open_url(egui::OpenUrl::new_tab(u)));
        }
        Event::Failed(m) => (w.error, w.frame, w.list, w.held) = (Some(m), None, None, 0),
        Event::Missing => { a.previews.web.remove(&tab); a.previews.missing = Some(a.settings.preview_browser.clone()); }
    }
}

fn cursor(c: &str) -> CursorIcon {
    match c {
        "pointer" => CursorIcon::PointingHand, "text" => CursorIcon::Text, "vertical-text" => CursorIcon::VerticalText, "none" => CursorIcon::None, "help" => CursorIcon::Help, "wait" => CursorIcon::Wait, "progress" => CursorIcon::Progress,
        "crosshair" => CursorIcon::Crosshair, "move" => CursorIcon::Move, "grab" => CursorIcon::Grab, "grabbing" => CursorIcon::Grabbing, "not-allowed" => CursorIcon::NotAllowed, "no-drop" => CursorIcon::NoDrop, "copy" => CursorIcon::Copy, "alias" => CursorIcon::Alias, "cell" => CursorIcon::Cell,
        "zoom-in" => CursorIcon::ZoomIn, "zoom-out" => CursorIcon::ZoomOut, "context-menu" => CursorIcon::ContextMenu, "all-scroll" => CursorIcon::AllScroll,
        "ew-resize" | "col-resize" | "e-resize" | "w-resize" => CursorIcon::ResizeHorizontal, "ns-resize" | "row-resize" | "n-resize" | "s-resize" => CursorIcon::ResizeVertical,
        "nesw-resize" | "ne-resize" | "sw-resize" => CursorIcon::ResizeNeSw, "nwse-resize" | "nw-resize" | "se-resize" => CursorIcon::ResizeNwSe,
        _ => CursorIcon::Default,
    }
}
