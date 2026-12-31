//! Dragging tabs: along their bar, to other panes and to the edges of a pane.

use crate::app::App;
use crate::icons::{self, Icon};
use crate::theme::Theme;
use crate::ui::TAB_H;
use egui::{Color32, CornerRadius, Id, LayerId, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, pos2, vec2};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Side { Left, Right, Top, Bottom }

/// Where the tab goes when it is let go now.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Target {
    /// Before the tab at this position, not counting the dragged one.
    Strip { pane: usize, at: usize },
    /// Into a new pane beside this one.
    Split { pane: usize, side: Side },
    /// To the end of a pane's tabs.
    Into { pane: usize },
}

pub struct Drag {
    pub tab: u64,
    /// Tells this drag from earlier ones in stored animations.
    pub serial: u64,
    /// The pointer's place within the tab.
    pub grab: Vec2,
    pub width: f32,
    pub title: Arc<egui::Galley>,
    pub dirty: bool,
    pub target: Option<Target>,
    /// The bar the tab snaps to at the moment.
    pub bar: Option<Rect>,
}

/// The position nearest to a tab whose left edge is at `x`, among tabs of
/// these widths that start at 0. The gap opened for it plays no part, so the
/// answer cannot flicker.
pub fn position(widths: &[f32], x: f32) -> usize {
    let mut best = (0, x.abs());
    let mut start = 0.0;
    for (i, w) in widths.iter().enumerate() {
        start += w;
        if (x - start).abs() < best.1 { best = (i + 1, (x - start).abs()); }
    }
    best.0
}

/// The part of a pane's body the pointer is in: an edge, or `None` in the middle.
pub fn side(r: Rect, p: Pos2) -> Option<Side> {
    let f = (p - r.min) / r.size();
    let d = [(f.x, Side::Left), (1.0 - f.x, Side::Right), (f.y, Side::Top), (1.0 - f.y, Side::Bottom)];
    d.into_iter().min_by(|a, b| a.0.total_cmp(&b.0)).filter(|d| d.0 < 0.3).map(|d| d.1)
}

/// The half of a pane a new one would take.
fn half(r: Rect, s: Side) -> Rect {
    let c = r.center();
    match s {
        Side::Left => Rect::from_min_max(r.min, pos2(c.x, r.max.y)),
        Side::Right => Rect::from_min_max(pos2(c.x, r.min.y), r.max),
        Side::Top => Rect::from_min_max(r.min, pos2(r.max.x, c.y)),
        Side::Bottom => Rect::from_min_max(pos2(r.min.x, c.y), r.max),
    }
}

/// Chooses a target within the body of a pane.
pub fn over_body(a: &mut App, pane: usize, body: Rect, p: Pos2) {
    let Some(d) = &a.drag else { return };
    if !body.contains(p) || d.target.is_some() { return; }
    let (tabs, own) = (a.panes[pane].tabs.len(), a.panes[pane].tabs.iter().any(|t| t.id == d.tab));
    let area = a.split.place(a.pane_area).0[pane];
    let fits = |s| if matches!(s, Side::Left | Side::Right) { area.w >= 2.0 * crate::panes::MIN } else { area.h >= 2.0 * crate::panes::MIN };
    let t = match side(body, p).filter(|s| fits(*s) && tabs > 0) {
        // Splitting off the only tab would change nothing.
        Some(_) if own && tabs == 1 => None,
        Some(side) => Some(Target::Split { pane, side }),
        None => (!own).then_some(Target::Into { pane }),
    };
    a.drag.as_mut().unwrap().target = t;
}

/// Paints the dragged tab and its target, and ends the drag.
pub fn finish(a: &mut App, ui: &mut Ui, bodies: &[Rect], t: &Theme) {
    let Some(d) = &a.drag else { return };
    let (p, down, esc) = ui.input(|i| (i.pointer.latest_pos(), i.pointer.primary_down(), i.key_pressed(egui::Key::Escape)));
    let Some(p) = p.filter(|_| !esc) else { a.drag = None; return };
    let paint = ui.ctx().layer_painter(LayerId::new(Order::Foreground, Id::unique("tab drag")));
    let zone = match d.target {
        Some(Target::Split { pane, side }) => bodies.get(pane).map(|r| half(*r, side)),
        Some(Target::Into { pane }) => bodies.get(pane).copied(),
        _ => None,
    };
    if let Some(z) = zone {
        paint.rect_filled(z.shrink(3.0), 4.0, t.accent.gamma_multiply(0.18));
        paint.rect_stroke(z.shrink(3.0), 4.0, Stroke::new(1.5, t.accent), StrokeKind::Inside);
    }
    // Along a bar the tab only moves sideways; elsewhere it follows freely.
    let mut min = p - d.grab;
    if let Some(b) = d.bar { min = pos2(min.x.clamp(b.min.x, (b.max.x - d.width).max(b.min.x)), b.min.y); }
    let r = Rect::from_min_size(min, vec2(d.width, TAB_H));
    paint.rect_filled(r.expand(1.0).translate(vec2(0.0, 1.0)), 4.0, Color32::from_black_alpha(70));
    paint.rect_filled(r, CornerRadius::same(3), t.editor);
    paint.rect_stroke(r, 3.0, Stroke::new(1.0, t.accent), StrokeKind::Inside);
    let clip = Rect::from_min_max(r.min + vec2(12.0, 0.0), pos2(r.max.x - 26.0, r.max.y));
    paint.with_clip_rect(clip).galley(pos2(clip.min.x, r.center().y - d.title.size().y / 2.0), d.title.clone(), t.text);
    if d.dirty { icons::paint(&paint, Rect::from_center_size(pos2(r.max.x - 15.0, r.center().y), vec2(10.0, 10.0)), Icon::Dot, t.accent); }
    // Keeps the drag alive, and everything below from reacting.
    ui.interact(r, Id::unique(("tab", d.tab)), Sense::click_and_drag());
    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    if down { return; }
    let d = a.drag.take().unwrap();
    match d.target {
        Some(Target::Strip { pane, at }) => a.move_tab(d.tab, pane, at),
        Some(Target::Into { pane }) => { let n = a.panes[pane].tabs.len(); a.move_tab(d.tab, pane, n) }
        Some(Target::Split { pane, side }) => a.split_off(d.tab, pane, matches!(side, Side::Top | Side::Bottom), matches!(side, Side::Left | Side::Top)),
        None => return,
    }
    crate::commands::focus_editor(a);
    ui.ctx().request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_nearest_position_is_chosen() {
        let w = [100.0, 50.0, 80.0];
        assert_eq!([-30.0, 49.0, 51.0, 120.0, 130.0, 189.0, 900.0].map(|x| position(&w, x)), [0, 0, 1, 1, 2, 2, 3]);
        assert_eq!(position(&[], 5.0), 0);
    }

    #[test]
    fn edges_split_and_the_middle_does_not() {
        let r = Rect::from_min_size(pos2(100.0, 50.0), vec2(400.0, 200.0));
        let at = |x: f32, y: f32| side(r, r.min + vec2(x, y));
        assert_eq!((at(10.0, 100.0), at(390.0, 100.0), at(200.0, 5.0), at(200.0, 195.0), at(200.0, 100.0)), (Some(Side::Left), Some(Side::Right), Some(Side::Top), Some(Side::Bottom), None));
        assert_eq!(half(r, Side::Bottom), Rect::from_min_max(pos2(100.0, 150.0), pos2(500.0, 250.0)));
    }
}
