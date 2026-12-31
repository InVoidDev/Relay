//! Pictures on screen: fitting, zooming and moving them, and live SVG drawings.

use crate::app::{App, DocId};
use crate::icons::{self, Icon};
use crate::theme::Theme;
use egui::{Color32, Key, Rect, RichText, Sense, TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Ui, Vec2, pos2, vec2};
use relay_preview::picture::{Pixels, Svg};
use std::sync::Arc;

/// Logical pixels per picture pixel.
const SCALES: std::ops::RangeInclusive<f32> = 0.01..=64.0;
const MARGIN: f32 = 12.0;

/// Which part of a picture is visible. The fitted size is 100 %.
#[derive(Clone)]
pub struct Canvas {
    /// Relative to the fitted size; without a value it stays fitted.
    zoom: Option<f32>,
    /// The point in the middle of the view, as a fraction of the picture.
    centre: Vec2,
    /// Drawings are enlarged to fill the panel. Small pictures are not.
    grow: bool,
    checker: Option<TextureHandle>,
}
impl Default for Canvas { fn default() -> Self { Self { zoom: None, centre: Vec2::splat(0.5), grow: false, checker: None } } }

impl Canvas {
    fn fitted(&self, body: Vec2, size: Vec2) -> f32 { let b = body - Vec2::splat(2.0 * MARGIN); (b.x / size.x).min(b.y / size.y).clamp(*SCALES.start(), if self.grow { *SCALES.end() } else { 1.0 }) }
    pub fn scale(&self, body: Vec2, size: Vec2) -> f32 { (self.fitted(body, size) * self.zoom.unwrap_or(1.0)).clamp(*SCALES.start(), *SCALES.end()) }
    /// The picture's place relative to the view.
    fn place(&self, body: Vec2, size: Vec2) -> Rect { let s = size * self.scale(body, size); Rect::from_min_size((body / 2.0 - self.centre * s).to_pos2(), s) }
    /// Keeps the picture in view: centred if it fits, or else without gaps at its edges.
    fn settle(&mut self, body: Vec2, size: Vec2) {
        let s = size * self.scale(body, size);
        for i in 0..2 { let half = body[i] / 2.0 / s[i]; self.centre[i] = if half >= 0.5 { 0.5 } else { self.centre[i].clamp(half, 1.0 - half) }; }
    }
    fn zoom_to(&mut self, body: Vec2, size: Vec2, scale: f32, anchor: Vec2) {
        let old = self.place(body, size);
        let at = (anchor - old.min.to_vec2()) / old.size();
        self.zoom = Some(scale.clamp(*SCALES.start(), *SCALES.end()) / self.fitted(body, size));
        self.centre = at - (anchor - body / 2.0) / (size * self.scale(body, size));
        self.settle(body, size);
    }
    pub fn zoom_by(&mut self, body: Vec2, size: Vec2, k: f32) { self.zoom_to(body, size, self.scale(body, size) * k, body / 2.0); }
    pub fn reset(&mut self) { *self = Self { checker: self.checker.take(), grow: self.grow, ..Default::default() }; }

    pub fn bar(&mut self, ui: &mut Ui, t: &Theme, body: Vec2, size: Vec2) {
        ui.spacing_mut().item_spacing.x = 3.0;
        let flat = |s: String| egui::Button::new(RichText::new(s).size(11.5).color(t.muted)).frame(false);
        let one = 1.0 / ui.ctx().pixels_per_point();
        if icons::button(ui, Icon::Minus, t.muted, "Smaller").clicked() { self.zoom_by(body, size, 1.0 / 1.25); }
        if ui.add(flat(format!("{:.0} %", self.scale(body, size) / self.fitted(body, size) * 100.0))).on_hover_text("Reset to the fitted size").clicked() { self.reset(); }
        if icons::button(ui, Icon::Plus, t.muted, "Larger").clicked() { self.zoom_by(body, size, 1.25); }
        if icons::toggle(ui, Icon::Page, self.zoom.is_none(), t.muted, t.accent, "Fit to the panel").clicked() { self.reset(); }
        if ui.add(flat("1:1".into())).on_hover_text("One picture pixel per screen pixel").clicked() { self.zoom_to(body, size, one, body / 2.0); }
    }

    /// Handles the mouse and keyboard, and paints. Returns the scale in use.
    pub fn show(&mut self, ui: &mut Ui, body: Rect, size: Vec2, image: Option<&TextureHandle>, transparent: bool, focus: bool) -> f32 {
        let b = body.size();
        let r = ui.interact(body, ui.scope_id().with("canvas"), Sense::click_and_drag());
        if focus || r.clicked() || r.drag_started() { r.request_focus(); }
        let real = size * self.scale(b, size);
        let movable = real.x > b.x || real.y > b.y;
        if movable && r.hovered() { ui.ctx().set_cursor_icon(if r.dragged() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab }); }
        let mut by = -r.drag_delta();
        if r.has_focus() {
            ui.memory_mut(|m| m.set_focus_lock_filter(r.id, egui::EventFilter { vertical_arrows: true, horizontal_arrows: true, ..Default::default() }));
            let k = |k| ui.input(|i| i.num_presses(k)) as f32 * 60.0;
            by += vec2(k(Key::ArrowRight) - k(Key::ArrowLeft), k(Key::ArrowDown) - k(Key::ArrowUp));
        }
        if ui.rect_contains_pointer(body) {
            let (d, scroll, p) = ui.input(|i| (i.zoom_delta(), i.smooth_scroll_delta(), i.pointer.latest_pos()));
            if d != 1.0 { self.zoom_to(b, size, self.scale(b, size) * d, p.map_or(b / 2.0, |p| p - body.min)); } else { by -= scroll; }
        }
        if r.double_clicked() {
            if self.zoom.is_none() { let at = r.interact_pointer_pos().map_or(b / 2.0, |p| p - body.min); self.zoom_to(b, size, 1.0 / ui.ctx().pixels_per_point(), at); } else { self.reset(); }
        }
        if by != Vec2::ZERO { self.centre += by / real; }
        self.settle(b, size);
        let at = self.place(b, size).translate(body.min.to_vec2());
        let p = ui.painter().with_clip_rect(body.intersect(ui.clip_rect()));
        let all = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        if transparent {
            // Neither white nor black drawings disappear on these greys.
            let c = self.checker.get_or_insert_with(|| {
                let (a, b) = (Color32::from_gray(150), Color32::from_gray(172));
                let o = TextureOptions { wrap_mode: TextureWrapMode::Repeat, ..TextureOptions::NEAREST };
                ui.ctx().load_texture("checker", egui::ColorImage::new([2, 2], vec![a, b, b, a]), o)
            });
            let seen = at.intersect(body);
            p.image(c.id(), seen, Rect::from_min_size(pos2(0.0, 0.0), seen.size() / 16.0), Color32::WHITE);
        }
        if let Some(i) = image { p.image(i.id(), at, all, Color32::WHITE); }
        self.scale(b, size)
    }
}

pub fn upload(ctx: &egui::Context, p: Pixels, real: (u32, u32)) -> TextureHandle {
    let img = egui::ColorImage::from_rgba_premultiplied([p.width as usize, p.height as usize], &p.rgba);
    // Icons are inspected pixel by pixel, photographs are not.
    let magnification = if real.0.max(real.1) <= 256 { TextureFilter::Nearest } else { TextureFilter::Linear };
    ctx.load_texture("picture", img, TextureOptions { magnification, minification: TextureFilter::Linear, mipmap_mode: Some(TextureFilter::Linear), ..Default::default() })
}

/// The drawing of an SVG document beside its source.
pub struct SvgLive {
    pub doc: DocId,
    canvas: Canvas,
    drawing: Option<(u64, Arc<Svg>)>,
    drawn: Option<(u64, f32, TextureHandle)>,
    seen: Option<u64>,
    busy: bool,
    error: Option<String>,
}
impl SvgLive { pub fn new(doc: DocId) -> Self { Self { doc, canvas: Canvas { grow: true, ..Default::default() }, drawing: None, drawn: None, seen: None, busy: false, error: None } } }

pub fn show_svg(a: &mut App, ui: &mut Ui, tab: u64, doc: DocId) {
    let t = a.theme.clone();
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.chrome);
    let (bar, body) = (Rect::from_min_size(full.min, vec2(full.width(), 28.0)), Rect::from_min_max(pos2(full.min.x, full.min.y + 28.0), full.max));
    let Some(version) = a.docs.get(&doc).map(|d| d.d.buffer.version) else { return };
    let l = a.previews.svg.entry(tab).or_insert_with(|| SvgLive::new(doc));
    if l.doc != doc { *l = SvgLive::new(doc); }
    // One step at a time in the background: reading the text, then drawing it.
    if !l.busy && l.seen != Some(version) {
        (l.busy, l.seen) = (true, Some(version));
        let text = a.docs[&doc].d.buffer.rope().clone();
        a.blocking(move || Svg::parse(&text.to_string()), move |a, r| {
            let Some(l) = a.previews.svg.get_mut(&tab).filter(|l| l.doc == doc) else { return };
            l.busy = false;
            // While something is being typed, the last correct drawing stays.
            match r { Ok(s) => { l.drawing = Some((version, Arc::new(s))); l.error = None; } Err(e) => l.error = Some(e) }
        });
    }
    let l = a.previews.svg.get_mut(&tab).unwrap();
    let Some((v, svg)) = l.drawing.clone() else {
        if let Some(e) = &l.error { crate::latex::hint(ui, body, &t, e, None); }
        return;
    };
    let size = Vec2::from(svg.size());
    crate::viewer::bar(ui, bar, |ui| {
        l.canvas.bar(ui, &t, body.size(), size);
        ui.add_space(8.0);
        match &l.error { Some(e) => ui.add(egui::Label::new(RichText::new(e).size(11.5).color(t.deleted)).truncate()).on_hover_text(e), None => ui.label(RichText::new(format!("{} × {}", size.x.round(), size.y.round())).size(11.5).color(t.muted)) };
    });
    let scale = l.canvas.show(ui, body, size, l.drawn.as_ref().map(|d| &d.2), true, false) * ui.ctx().pixels_per_point();
    if !l.busy && l.drawn.as_ref().is_none_or(|d| (d.0, d.1) != (v, scale)) {
        l.busy = true;
        a.blocking(move || svg.draw(scale), move |a, r| {
            let ctx = a.ctx.clone();
            let Some(l) = a.previews.svg.get_mut(&tab).filter(|l| l.doc == doc) else { return };
            l.busy = false;
            match r { Ok(p) => { let real = (p.width.max(1000), p.height); l.drawn = Some((v, scale, upload(&ctx, p, real))); } Err(e) => { l.error = Some(e); l.drawing = None; } }
        });
    }
}

#[cfg(test)]
impl SvgLive { pub fn state(&self) -> (Option<u64>, Option<&str>) { (self.drawn.as_ref().map(|d| d.0), self.error.as_deref()) } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_fit_and_stay_in_view() {
        let (body, size) = (vec2(424.0, 224.0), vec2(1000.0, 1000.0));
        let mut c = Canvas::default();
        assert_eq!((c.scale(body, size), c.scale(body, vec2(16.0, 16.0))), (0.2, 1.0), "small pictures keep their size");
        // The point under the pointer stays there.
        let anchor = vec2(212.0, 200.0);
        let before = (anchor - c.place(body, size).min.to_vec2()) / c.place(body, size).size();
        c.zoom_to(body, size, 2.0, anchor);
        let after = (anchor - c.place(body, size).min.to_vec2()) / c.place(body, size).size();
        assert!((before - after).length() < 1e-3, "{before} {after}");
        c.centre = vec2(-5.0, 5.0);
        c.settle(body, size);
        let r = c.place(body, size);
        assert!(r.min.x.abs() < 0.01 && (r.max.y - body.y).abs() < 0.01, "{r}");
        c.reset();
        assert_eq!(c.place(body, size).center(), (body / 2.0).to_pos2());
    }
}
