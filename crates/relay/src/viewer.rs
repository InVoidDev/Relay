//! Tabs that show a file instead of editing it: PDF documents and pictures.

use crate::app::{App, Tab, TabKind};
use crate::latex::hint;
use crate::pages::{Fit, PageView};
use crate::picture::{Canvas, upload};
use crate::theme::Theme;
use egui::{Align, Key, Layout, Rect, RichText, TextEdit, TextureHandle, Ui, UiBuilder, Vec2, pos2, vec2};
use relay_core::sync::{self, Base, Loaded};
use relay_core::vault::Secret;
use relay_core::{FsError, Location, path};
use relay_preview::picture;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// These files are larger than text usually is.
pub const MAX_FILE: u64 = 512 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind { Pdf, Picture }

/// What a file is, going by its name.
pub fn by_name(p: &str) -> Option<Kind> {
    match path::extension(p).to_lowercase().as_str() {
        "pdf" => Some(Kind::Pdf),
        "png" | "jpg" | "jpeg" | "jfif" | "webp" | "gif" | "bmp" | "ico" | "tif" | "tiff" => Some(Kind::Picture),
        _ => None,
    }
}
/// What a file without a telling name is, going by its first bytes.
pub fn by_content(d: &[u8]) -> Option<Kind> {
    let is = |m: &[u8]| d.starts_with(m);
    if is(b"%PDF-") { return Some(Kind::Pdf); }
    let pictures: [&[u8]; 6] = [b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF87a", b"GIF89a", b"II*\0", b"MM\0*"];
    (pictures.iter().any(|m| is(m)) || is(b"RIFF") && d.get(8..12) == Some(b"WEBP")).then_some(Kind::Picture)
}

#[derive(Clone)]
struct Image { canvas: Canvas, picture: Option<(TextureHandle, (u32, u32), &'static str, bool)>, generation: u64 }

enum Shows { Pdf(Box<PageView>), Picture(Image) }

pub struct Viewer {
    pub location: Location,
    shows: Shows,
    /// Kept for further tabs with the same document.
    data: Option<Arc<Vec<u8>>>,
    base: Option<Base>,
    /// Only in memory, for when the document changes.
    password: Secret,
    typed: String,
    error: Option<String>,
    missing: bool,
    checking: bool,
    checked: Option<Instant>,
    body: Vec2,
}

impl Viewer {
    fn is(&self, l: &Location) -> bool { self.location == *l }
    pub fn pages(&mut self) -> Option<&mut PageView> { if let Shows::Pdf(p) = &mut self.shows { Some(p) } else { None } }
    pub fn is_pdf(&self) -> bool { matches!(self.shows, Shows::Pdf(_)) }
    pub fn position(&self) -> f32 { if let Shows::Pdf(p) = &self.shows { p.position().y } else { 0.0 } }
    /// Larger, smaller or, with `None`, back to the fitted size.
    pub fn zoom(&mut self, by: Option<f32>) {
        match (&mut self.shows, by) {
            (Shows::Pdf(p), Some(k)) => p.zoom_by(self.body, k),
            (Shows::Pdf(p), None) => p.zoom_reset(),
            (Shows::Picture(i), Some(k)) => if let Some(p) = &i.picture { let s = vec2(p.1.0 as f32, p.1.1 as f32); i.canvas.zoom_by(self.body, s, k) },
            (Shows::Picture(i), None) => i.canvas.reset(),
        }
    }
}

impl Tab {
    pub fn viewer(&self) -> Option<&Viewer> { if let TabKind::View(v) = &self.kind { Some(v) } else { None } }
    pub fn viewer_mut(&mut self) -> Option<&mut Viewer> { if let TabKind::View(v) = &mut self.kind { Some(v) } else { None } }
    pub fn shows(&self, l: &Location) -> bool { self.viewer().is_some_and(|v| v.is(l)) }
}

impl App {
    /// Whether some tab already views this file.
    pub fn is_viewed(&self, l: &Location) -> bool { self.panes.iter().flat_map(|p| &p.tabs).any(|t| t.shows(l)) }

    /// A tab for a file that is not text. Without data it is loaded once visible.
    pub fn viewer_tab(&mut self, l: Location, kind: Kind, loaded: Option<Loaded>, position: f32) -> Tab {
        let id = self.id();
        let shows = match kind {
            Kind::Picture => Shows::Picture(Image { canvas: Canvas::default(), picture: None, generation: 0 }),
            Kind::Pdf => {
                let post = self.poster();
                let mut p = PageView::new(move |e| post(Box::new(move |a: &mut App| {
                    let ctx = a.ctx.clone();
                    if let Some(p) = a.tab_by_id(id).and_then(|t| t.viewer_mut()?.pages()) { p.event(&ctx, e); }
                })), Fit::Page);
                p.go_to(vec2(0.0, position));
                Shows::Pdf(Box::new(p))
            }
        };
        let mut v = Viewer { location: l, shows, data: None, base: None, password: Secret::new(String::new()), typed: String::new(), error: None, missing: false, checking: false, checked: None, body: Vec2::ZERO };
        if let Some(l) = loaded { self.fill(id, &mut v, l); }
        let mut t = self.new_tab(TabKind::View(Box::new(v)));
        t.id = id;
        t
    }
    /// A second view of a file that is already open.
    pub fn viewer_copy(&mut self, l: &Location) -> Option<Tab> {
        let v = self.panes.iter().flat_map(|p| &p.tabs).find_map(|t| t.viewer().filter(|v| v.is(l)))?;
        let (kind, at) = (if v.is_pdf() { Kind::Pdf } else { Kind::Picture }, v.position());
        let (data, base, password) = (v.data.clone(), v.base.clone(), v.password.clone());
        let image = if let Shows::Picture(i) = &v.shows { Some(i.clone()) } else { None };
        let mut t = self.viewer_tab(l.clone(), kind, None, at);
        let n = t.viewer_mut().unwrap();
        (n.data, n.password) = (data, password);
        if let (Some(d), Shows::Pdf(p)) = (&n.data, &mut n.shows) { p.load(d.clone(), n.password.expose()); n.base = base.clone(); }
        if let (Some(i), Shows::Picture(p)) = (image, &mut n.shows) && i.picture.is_some() { *p = i; n.base = base; }
        Some(t)
    }
    /// Shows new content, keeping the place and zoom.
    fn fill(&self, tab: u64, v: &mut Viewer, l: Loaded) {
        (v.base, v.missing, v.error) = (Some(l.base), false, None);
        match &mut v.shows {
            Shows::Pdf(p) => { let d = Arc::new(l.data); v.data = Some(d.clone()); p.load(d, v.password.expose()); }
            Shows::Picture(i) => {
                i.generation += 1;
                let (n, side) = (i.generation, self.ctx.input(|i| i.max_texture_side).clamp(1024, 8192) as u32);
                self.blocking(move || picture::decode(&l.data, side), move |a, r| {
                    let ctx = a.ctx.clone();
                    let Some(v) = a.tab_by_id(tab).and_then(|t| t.viewer_mut()) else { return };
                    let Shows::Picture(i) = &mut v.shows else { return };
                    if i.generation != n { return; }
                    match r {
                        Ok(p) => { i.picture = Some((upload(&ctx, p.pixels, p.size), p.size, p.format, p.transparent)); v.error = None; }
                        Err(e) => v.error = Some(e),
                    }
                });
            }
        }
    }

    /// Looks whether the file changed, and loads it if so or if not done yet.
    pub fn check_view(&mut self, tab: u64) {
        let Some(l) = self.tab_by_id(tab).and_then(|t| t.viewer()).map(|v| v.location.clone()) else { return };
        if !self.engine.state(&l.machine).online() { return; }
        let v = self.tab_by_id(tab).and_then(|t| t.viewer_mut()).unwrap();
        if v.checking || v.checked.is_some_and(|c| c.elapsed() < Duration::from_secs(1)) { return; }
        (v.checking, v.checked) = (true, Some(Instant::now()));
        let known = v.base.as_ref().map(|b| (b.stat.mtime, b.stat.size));
        let (m, l2) = (self.engine.machine(&l.machine), l.clone());
        self.task(async move {
            // Large files are fetched again only after a change.
            if let Some(k) = known { match m.stat(&l2.path).await { Ok(s) if (s.mtime, s.size) == k => return None, Ok(_) => {} Err(e) => return Some(Err(e)) } }
            Some(sync::load(&*m, &l2.path, MAX_FILE).await)
        }, move |a, r| {
            let Some(mut kind) = a.tab_by_id(tab).filter(|t| t.shows(&l)).map(|t| std::mem::replace(&mut t.kind, TabKind::Doc(0))) else {
                if let Some(v) = a.tab_by_id(tab).and_then(|t| t.viewer_mut()) { v.checking = false; }
                return;
            };
            if let TabKind::View(v) = &mut kind {
                v.checking = false;
                match r {
                    None => v.missing = false,
                    Some(Ok(l)) if v.base.as_ref().is_some_and(|b| b.hash == l.base.hash) => (v.base, v.missing) = (Some(l.base), false),
                    Some(Ok(l)) => a.fill(tab, v, l),
                    Some(Err(FsError::Disconnected)) => {}
                    Some(Err(FsError::NotFound)) if v.base.is_some() => v.missing = true,
                    Some(Err(e)) => v.error = Some(e.to_string()),
                }
            }
            if let Some(t) = a.tab_by_id(tab) { t.kind = kind; }
        });
    }
}

/// A row of controls above a document.
pub fn bar(ui: &mut Ui, r: Rect, f: impl FnOnce(&mut Ui)) {
    ui.scope_builder(UiBuilder::new().max_rect(r.shrink2(vec2(6.0, 0.0))).layout(Layout::left_to_right(Align::Center)), f);
}

pub fn show(a: &mut App, ui: &mut Ui, v: &mut Viewer, focus: &mut bool, t: &Theme) {
    let state = a.engine.state(&v.location.machine);
    let name = a.engine.title(&v.location.machine);
    let has = match &v.shows { Shows::Pdf(p) => !p.is_empty(), Shows::Picture(i) => i.picture.is_some() };
    let notice = if !state.online() && has { Some((format!("{name} is not connected. This is the version last received."), true, t.modified)) }
        else if v.missing { Some((format!("This file no longer exists on {name}."), false, t.deleted)) } else { None };
    if let Some((text, connect, color)) = notice {
        egui::Frame::new().fill(t.raised).inner_margin(egui::Margin::symmetric(10, 4)).show(ui, |ui| ui.horizontal(|ui| {
            ui.label(RichText::new(text).color(color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| if connect && ui.small_button("Connect").clicked() { a.connect(&v.location.machine); });
        }));
    }
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let (top, body) = (Rect::from_min_size(full.min, vec2(full.width(), 28.0)), Rect::from_min_max(pos2(full.min.x, full.min.y + 28.0), full.max));
    v.body = body.size();
    let locked = if let Shows::Pdf(p) = &mut v.shows { p.error.clone() } else { None };
    if let Some((e, true)) = &locked { return unlock(ui, body, v, e, t); }
    if !has {
        let text = v.error.clone().or(locked.map(|e| e.0));
        if !state.online() && text.is_none() {
            if hint(ui, body, t, &format!("Waiting for {name}."), Some("Connect")).is_some() { a.connect(&v.location.machine); }
        } else { hint(ui, body, t, &text.unwrap_or_else(|| "Loading…".into()), None); }
        return;
    }
    let want = std::mem::take(focus);
    let note = |ui: &mut Ui, s: &str, c| { ui.add_space(8.0); ui.add(egui::Label::new(RichText::new(s).size(11.5).color(c)).truncate()); };
    match &mut v.shows {
        Shows::Pdf(p) => {
            let l = p.layout(body.size());
            bar(ui, top, |ui| {
                p.bar(ui, t, &l);
                if p.is_loading() { note(ui, "Loading…", t.muted); } else if let Some((e, _)) = &p.error { note(ui, &format!("The file changed. {e}"), t.deleted); }
            });
            p.show(ui, t, body, want);
        }
        Shows::Picture(i) => {
            let Some((tex, size, format, transparent)) = i.picture.clone() else { return };
            let s = vec2(size.0 as f32, size.1 as f32);
            bar(ui, top, |ui| {
                i.canvas.bar(ui, t, body.size(), s);
                note(ui, &format!("{} × {}   {format}", size.0, size.1), t.muted);
                if let Some(e) = &v.error { note(ui, &format!("The file changed. {e}"), t.deleted); }
            });
            i.canvas.show(ui, body, s, Some(&tex), transparent, want);
        }
    }
}

fn unlock(ui: &mut Ui, r: Rect, v: &mut Viewer, text: &str, t: &Theme) {
    let area = Rect::from_center_size(r.center(), vec2((r.width() - 40.0).clamp(60.0, 280.0), 110.0));
    ui.scope_builder(UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Center)), |ui| {
        ui.label(RichText::new(text).color(t.muted));
        ui.add_space(6.0);
        let e = ui.add(TextEdit::singleline(&mut v.typed).password(true).hint_text("Password").desired_width(f32::INFINITY));
        let enter = e.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.add_space(4.0);
        if (ui.button("Open").clicked() || enter) && !v.typed.is_empty() {
            v.password = Secret::new(std::mem::take(&mut v.typed));
            if let Shows::Pdf(p) = &mut v.shows { p.error = None; p.unlock(v.password.expose()); }
        }
    });
}

#[cfg(test)]
impl Viewer {
    /// Something is shown completely; its number of pages or its size, and any error.
    pub fn state(&self) -> (Option<(usize, usize)>, Option<String>) {
        match &self.shows {
            Shows::Pdf(p) => (p.is_drawn().then(|| (p.count(), 0)), self.error.clone().or(p.error.clone().map(|e| e.0))),
            Shows::Picture(i) => (i.picture.as_ref().map(|p| (p.1.0 as usize, p.1.1 as usize)), self.error.clone()),
        }
    }
    pub fn enter(&mut self, p: &str) { if let Shows::Pdf(v) = &mut self.shows { v.error = None; v.unlock(p); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_recognized() {
        assert_eq!((by_name("/a/B.PDF"), by_name("x.jpeg"), by_name("x.svg"), by_name("pdf"), by_name("main.rs")), (Some(Kind::Pdf), Some(Kind::Picture), None, None, None));
        assert_eq!((by_content(b"%PDF-1.7\n"), by_content(b"GIF89a.."), by_content(b"RIFF\0\0\0\0WEBPVP8 "), by_content(b"RIFF\0\0\0\0WAVE"), by_content(b"BMW is a car")), (Some(Kind::Pdf), Some(Kind::Picture), Some(Kind::Picture), None, None));
    }
}
