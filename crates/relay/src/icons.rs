//! Small vector icons, drawn directly so they stay sharp at any scale.

use egui::{Color32, Painter, Pos2, Rect, Stroke, StrokeKind, pos2, vec2};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon { Server, Laptop, Sidebar, Terminal, ChevronRight, ChevronDown, ChevronUp, Close, Plus, Minus, Refresh, Width, Page, Eye, Dot, Lock, Unlock, Folder }

pub fn paint(p: &Painter, r: Rect, icon: Icon, color: Color32) {
    let s = r.width().min(r.height());
    let c = r.center();
    let u = s / 16.0;
    let st = Stroke::new((1.3 * u).max(1.0), color);
    let at = |x: f32, y: f32| pos2(c.x + (x - 8.0) * u, c.y + (y - 8.0) * u);
    let line = |a: (f32, f32), b: (f32, f32)| { p.line_segment([at(a.0, a.1), at(b.0, b.1)], st); };
    let boxed = |a: (f32, f32), b: (f32, f32), round: f32| {
        p.rect_stroke(Rect::from_min_max(at(a.0, a.1), at(b.0, b.1)), round * u, st, StrokeKind::Middle);
    };
    match icon {
        Icon::Server => {
            boxed((2.5, 2.5), (13.5, 7.2), 1.2);
            boxed((2.5, 8.8), (13.5, 13.5), 1.2);
            p.circle_filled(at(5.0, 4.85), 0.95 * u, color);
            p.circle_filled(at(5.0, 11.15), 0.95 * u, color);
        }
        Icon::Laptop => { boxed((3.5, 3.5), (12.5, 10.5), 1.0); line((1.8, 12.8), (14.2, 12.8)); }
        Icon::Sidebar => { boxed((2.0, 3.0), (14.0, 13.0), 1.5); line((6.3, 3.0), (6.3, 13.0)); }
        Icon::Terminal => { boxed((2.0, 3.0), (14.0, 13.0), 1.5); line((4.6, 6.0), (6.8, 8.0)); line((6.8, 8.0), (4.6, 10.0)); line((8.2, 10.4), (11.2, 10.4)); }
        Icon::ChevronRight => { line((6.0, 4.0), (10.0, 8.0)); line((10.0, 8.0), (6.0, 12.0)); }
        Icon::ChevronDown => { line((4.0, 6.0), (8.0, 10.0)); line((8.0, 10.0), (12.0, 6.0)); }
        Icon::ChevronUp => { line((4.0, 10.0), (8.0, 6.0)); line((8.0, 6.0), (12.0, 10.0)); }
        Icon::Minus => line((3.5, 8.0), (12.5, 8.0)),
        Icon::Width => { line((2.5, 3.5), (2.5, 12.5)); line((13.5, 3.5), (13.5, 12.5)); line((4.5, 8.0), (11.5, 8.0)); line((4.5, 8.0), (6.5, 6.0)); line((4.5, 8.0), (6.5, 10.0)); line((11.5, 8.0), (9.5, 6.0)); line((11.5, 8.0), (9.5, 10.0)); }
        Icon::Page => { boxed((4.0, 2.2), (12.0, 13.8), 1.0); line((6.2, 5.6), (9.8, 5.6)); line((6.2, 8.0), (9.8, 8.0)); line((6.2, 10.4), (8.4, 10.4)); }
        Icon::Refresh => {
            let arc: Vec<Pos2> = (0..=20).map(|i| { let a = 0.6 + i as f32 / 20.0 * 5.0; at(8.0 + 5.0 * a.cos(), 8.0 + 5.0 * a.sin()) }).collect();
            let tip = arc[20];
            p.line(arc, st);
            p.line_segment([tip, tip + vec2(0.3, 3.4) * u], st);
            p.line_segment([tip, tip + vec2(-3.4, 0.4) * u], st);
        }
        Icon::Close => { line((4.5, 4.5), (11.5, 11.5)); line((11.5, 4.5), (4.5, 11.5)); }
        Icon::Plus => { line((8.0, 3.5), (8.0, 12.5)); line((3.5, 8.0), (12.5, 8.0)); }
        Icon::Eye => {
            // Two arcs meeting at the corners, around the iris.
            for side in [-1.0, 1.0] { p.line((0..=16).map(|i| { let x = i as f32 / 8.0 - 1.0; at(8.0 + 6.6 * x, 8.0 + side * 4.6 * (1.0 - x * x).powf(0.8)) }).collect(), st); }
            p.circle_stroke(c, 2.1 * u, st);
        }
        Icon::Dot => { p.circle_filled(c, 3.2 * u, color); }
        Icon::Lock => { boxed((4.0, 7.2), (12.0, 13.2), 1.0); boxed((5.8, 3.2), (10.2, 7.2), 2.0); }
        Icon::Unlock => { boxed((4.0, 7.2), (12.0, 13.2), 1.0); line((5.8, 7.2), (5.8, 3.2)); line((5.8, 3.2), (10.2, 3.2)); line((10.2, 3.2), (10.2, 4.6)); }
        Icon::Folder => { boxed((2.0, 5.0), (14.0, 12.8), 1.0); line((2.4, 5.0), (3.4, 3.4)); line((3.4, 3.4), (6.6, 3.4)); line((6.6, 3.4), (7.8, 5.0)); }
    }
}

/// A flat icon button.
pub fn button(ui: &mut egui::Ui, icon: Icon, color: Color32, tip: &str) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(22.0, 20.0), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
    let v = ui.visuals();
    let k = crate::motion::glow(ui.ctx(), ui.painter(), r, 3.0, v.widgets.hovered.bg_fill, resp.id, resp.hovered());
    paint(ui.painter(), Rect::from_center_size(r.center(), vec2(14.0, 14.0)), icon, color.lerp_to_gamma(v.text_color(), k));
    if tip.is_empty() { resp } else { resp.on_hover_text(tip) }
}

/// A button that stays marked while something is on.
pub fn toggle(ui: &mut egui::Ui, icon: Icon, on: bool, off: Color32, accent: Color32, tip: &str) -> egui::Response {
    let under = ui.painter().add(egui::Shape::Noop);
    let k = crate::motion::slide(ui.ctx(), ui.next_auto_id().with("on"), on);
    let r = button(ui, icon, off.lerp_to_gamma(accent, k), tip);
    if k > 0.0 { ui.painter().set(under, egui::Shape::rect_filled(r.rect, 3.0, accent.gamma_multiply(0.22 * k))); }
    r
}

/// The Relay mark, with the geometry of `assets/relay.svg`.
pub fn logo(p: &Painter, r: Rect, line: Color32, dots: Color32) {
    let k = (r.width() / 100.0).min(r.height() / 80.0);
    let o = r.center() - vec2(50.0, 40.0) * k;
    let at = |x: f32, y: f32| -> Pos2 { o + vec2(x, y) * k };
    let st = Stroke::new(5.0 * k, line);
    let paths: [&[(f32, f32)]; 2] = [&[(22.0, 18.0), (54.0, 18.0), (76.0, 40.0), (54.0, 62.0), (22.0, 62.0)], &[(43.0, 18.0), (21.0, 40.0), (43.0, 62.0)]];
    for path in paths {
        let pts: Vec<Pos2> = path.iter().map(|q| at(q.0, q.1)).collect();
        // Round caps and joins.
        for q in &pts { p.circle_filled(*q, 2.5 * k, line); }
        p.line(pts, st);
    }
    for y in [18.0, 62.0] { p.circle_filled(at(22.0, y), 5.0 * k, dots); }
}

/// The window icon, rasterised from the same geometry.
pub fn window_icon() -> egui::IconData {
    const N: usize = 128;
    let seg = |p: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let t = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        ((p.0 - a.0 - t * dx).powi(2) + (p.1 - a.1 - t * dy).powi(2)).sqrt()
    };
    let lines = [((22., 18.), (54., 18.)), ((54., 18.), (76., 40.)), ((76., 40.), (54., 62.)), ((54., 62.), (22., 62.)), ((43., 18.), (21., 40.)), ((21., 40.), (43., 62.))];
    let mut rgba = Vec::with_capacity(N * N * 4);
    for y in 0..N {
        for x in 0..N {
            let k = 100.0 / N as f32;
            let p = ((x as f32 + 0.5) * k, (y as f32 + 0.5) * k - 10.0);
            let cover = |d: f32| (0.5 - d / k).clamp(0.0, 1.0);
            let l = cover(lines.iter().map(|(a, b)| seg(p, *a, *b)).fold(f32::MAX, f32::min) - 2.5);
            let dot = |cy: f32| ((p.0 - 22.0).powi(2) + (p.1 - cy).powi(2)).sqrt() - 5.0;
            let d = cover(dot(18.0).min(dot(62.0)));
            let mix = |a: f32, b: f32| (a * (1.0 - d) + b * d) as u8;
            rgba.extend([mix(228., 128.), mix(233., 149.), mix(239., 173.), (l.max(d) * 255.0) as u8]);
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}
