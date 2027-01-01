//! Short transitions: what opens slides in, what the pointer is over lights up.
//!
//! Nothing here is asked for again once it has arrived, so a window that is
//! left alone still draws nothing. All of it can be switched off.

use crate::icons;
use egui::theme::{DefaultStyle, StyleProvider};
use egui::widget_style::{ButtonStyle, StyleArgs, WidgetState};
use egui::{Color32, Context, Id, Painter, Rect, pos2};
use std::collections::HashMap;

/// Panels, previews, menus and dialogs, in seconds.
pub const SLIDE: f32 = 0.16;
/// Everything that follows the pointer, which must not lag behind it.
const HOVER: f32 = 0.10;

pub fn apply(ctx: &Context, on: bool) {
    ctx.all_styles_mut(|s| s.animation_time = if on { SLIDE } else { 0.0 });
    ctx.add_widget_theme::<ButtonStyle>(Buttons::default());
}
fn on(ctx: &Context) -> bool { ctx.global_style().animation_time > 0.0 }

/// From 0 to 1 and back, for states that last. At once in the right place when asked for the first time.
pub fn slide(ctx: &Context, id: Id, open: bool) -> f32 { ctx.animate_bool_responsive(id, open) }

/// What lights up at the moment or still fades: progress, and the pass and time of the last look at it.
#[derive(Clone, Default)]
struct Lit(HashMap<Id, (f32, u64, f64)>);

/// The same for what comes and goes. Only what is lit takes up any memory, and
/// what was not there in the last frame starts again from nothing.
pub fn hover(ctx: &Context, id: Id, lit: bool) -> f32 { glide(ctx, id, lit, HOVER) }
/// From 0 to 1 when something is first shown.
pub fn appear(ctx: &Context, id: Id) -> f32 { glide(ctx, id, true, SLIDE) }

fn glide(ctx: &Context, id: Id, lit: bool, time: f32) -> f32 {
    if !on(ctx) { return lit as u8 as f32; }
    let (pass, now, step) = (ctx.cumulative_pass_nr(), ctx.input(|i| i.time), ctx.input(|i| i.stable_dt).min(0.05));
    let k = ctx.data_mut(|d| {
        let all = &mut d.get_temp_mut_or_default::<Lit>(Id::unique("lit")).0;
        let old = all.get(&id).copied().filter(|x| x.1 + 1 >= pass);
        if old.is_none() && !lit { all.remove(&id); return 0.0; }
        let (from, _, at) = old.unwrap_or((0.0, pass, now - step as f64));
        let by = ((now - at) as f32).clamp(0.0, step) / time;
        let k = (if lit { from + by } else { from - by }).clamp(0.0, 1.0);
        if old.is_none() { all.retain(|_, x| x.1 + 1 >= pass); }
        if k > 0.0 || lit { all.insert(id, (k, pass, now)); } else { all.remove(&id); }
        k
    });
    if if lit { k < 1.0 } else { k > 0.0 } { ctx.request_repaint(); }
    // Quick at first, then settling.
    1.0 - (1.0 - k).powi(2)
}

/// A colour that fades in over nothing.
pub fn tint(c: Color32, k: f32) -> Color32 { if k >= 1.0 { c } else { c.gamma_multiply(k) } }
/// Lights up `r` behind what will be painted next.
pub fn glow(ctx: &Context, p: &Painter, r: Rect, round: f32, c: Color32, id: Id, lit: bool) -> f32 {
    let k = hover(ctx, id, lit);
    if k > 0.0 { p.rect_filled(r, round, tint(c, k)); }
    k
}

/// The arrow of something that can be opened: to the right at 0, downwards at 1.
pub fn arrow(p: &Painter, r: Rect, k: f32, color: Color32) {
    if k <= 0.0 { return icons::paint(p, r, icons::Icon::ChevronRight, color); }
    if k >= 1.0 { return icons::paint(p, r, icons::Icon::ChevronDown, color); }
    let (u, turn) = (r.width().min(r.height()) / 16.0, egui::emath::Rot2::from_angle(k * std::f32::consts::FRAC_PI_2));
    let at = |x: f32, y: f32| r.center() + turn * (pos2(x, y) - pos2(8.0, 8.0)) * u;
    p.line(vec![at(6.0, 4.0), at(10.0, 8.0), at(6.0, 12.0)], egui::Stroke::new((1.3 * u).max(1.0), color));
}

/// Ordinary buttons and the items of menus as egui draws them, but fading.
/// egui does not say which button it asks about, so they are counted within
/// what contains them, much as it numbers them itself.
#[derive(Default)]
struct Buttons { pass: u64, seen: HashMap<Id, usize> }

impl StyleProvider<ButtonStyle> for Buttons {
    fn style(&mut self, a: &StyleArgs<'_>) -> ButtonStyle {
        let pass = a.ctx.cumulative_pass_nr();
        if self.pass != pass { self.pass = pass; self.seen.clear(); }
        let n = self.seen.entry(a.stack.unique_id).or_default();
        *n += 1;
        let k = hover(a.ctx, a.stack.unique_id.with(("button", *n)), matches!(a.state, WidgetState::Hovered | WidgetState::Active));
        let of = |state| DefaultStyle.style(&StyleArgs { classes: a.classes, state, stack: a.stack, style: a.style, ctx: a.ctx });
        if !matches!(a.state, WidgetState::Hovered | WidgetState::Inactive) || k == 0.0 || k == 1.0 { return of(a.state); }
        let (rest, mut lit) = (of(WidgetState::Inactive), of(WidgetState::Hovered));
        lit.atom_layout.frame.fill = rest.atom_layout.frame.fill.lerp_to_gamma(lit.atom_layout.frame.fill, k);
        lit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames 10 ms apart, until nothing asks for another one.
    fn settle(ctx: &Context, now: &mut f64, mut f: impl FnMut(&Context) -> f32) -> Vec<f32> {
        let mut seen = Vec::new();
        for _ in 0..200 {
            *now += 0.01;
            let mut k = 0.0;
            let mut out = ctx.run_ui(egui::RawInput { time: Some(*now), predicted_dt: 0.01, ..Default::default() }, |ui| k = f(ui.ctx()));
            out.textures_delta.clear();
            seen.push(k);
            if out.viewport_output.values().all(|v| v.repaint_delay > std::time::Duration::from_secs(1)) { return seen; }
        }
        panic!("it never comes to rest: {seen:?}");
    }

    #[test]
    fn transitions_are_smooth_and_come_to_rest() {
        let ctx = Context::default();
        apply(&ctx, true);
        let (id, mut now) = (Id::unique("x"), 1.0);
        for lit in [true, false, true] {
            let v = settle(&ctx, &mut now, |c| hover(c, id, lit));
            assert!(v.len() > 5 && v.len() < 20, "{v:?}");
            assert!(v.windows(2).all(|w| if lit { w[0] <= w[1] } else { w[0] >= w[1] }), "{v:?}");
            assert_eq!(*v.last().unwrap(), lit as u8 as f32);
        }
        // What was away for a while starts again.
        for _ in 0..3 { settle(&ctx, &mut now, |_| 0.0); }
        assert!(settle(&ctx, &mut now, |c| appear(c, id))[0] < 0.5);
        // What has faded is forgotten.
        settle(&ctx, &mut now, |c| hover(c, id, false));
        assert!(ctx.data_mut(|d| d.get_temp::<Lit>(Id::unique("lit"))).unwrap().0.is_empty());
        apply(&ctx, false);
        assert_eq!(hover(&ctx, id, true), 1.0);
        assert_eq!(slide(&ctx, Id::unique("y"), true), 1.0);
    }
}
