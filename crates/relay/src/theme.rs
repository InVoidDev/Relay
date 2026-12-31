//! Color themes: built in, or JSON files in the `themes` config folder.

use egui::{Color32, CornerRadius, Stroke, Visuals};
use relay_core::highlight::STYLES;
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub Color32);

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Color32::from_hex(&s).map(Rgb).map_err(|_| serde::de::Error::custom(format!("invalid color {s}")))
    }
}

macro_rules! theme {
    ($($(#[$m:meta])* $f:ident),* $(,)?) => {
        #[derive(Clone, Debug)]
        pub struct Theme {
            pub name: String,
            pub dark: bool,
            $($(#[$m])* pub $f: Color32,)*
            /// Indexed by highlight style.
            pub syntax: Vec<Color32>,
        }
        /// The interface colours of a built-in theme.
        struct Ui { $($f: u32),* }
        impl Theme {
            fn built(name: &str, dark: bool, u: &Ui, s: &Syntax) -> Self {
                let mut t = Self { name: name.into(), dark, $($f: rgb(u.$f),)* syntax: Vec::new() };
                t.syntax = STYLES.iter().map(|(n, _)| s.color(n, &t)).collect();
                t
            }
            fn set(&mut self, k: &str, v: Color32) { match k { $(stringify!($f) => self.$f = v,)* _ => log::warn!("theme {}: unknown color {k}", self.name) } }
        }
    };
}

theme! {
    /// Text areas: editor, terminal, input fields.
    editor,
    /// Menu, tab strip and status bar.
    chrome,
    sidebar,
    /// Menus, dialogs, palettes and notices.
    raised,
    border,
    text, muted, faint, accent,
    hover, selected, selection,
    /// The current line.
    line,
    caret, find,
    added, modified, deleted,
    /// Further terminal colours; the others follow from the ones above.
    blue, magenta, cyan,
}

fn rgb(v: u32) -> Color32 { Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8) }

struct Syntax { comment: u32, string: u32, escape: u32, number: u32, keyword: u32, operator: u32, types: u32, function: u32, parameter: u32, tag: u32, attribute: u32, heading: u32, emphasis: u32, punctuation: u32, invalid: u32 }

impl Syntax {
    fn color(&self, style: &str, t: &Theme) -> Color32 {
        rgb(match style {
            "comment" => self.comment, "string" => self.string, "escape" => self.escape, "number" | "constant" => self.number,
            "keyword" => self.keyword, "operator" => self.operator, "type" => self.types, "function" | "link" => self.function,
            "parameter" => self.parameter, "tag" => self.tag, "attribute" => self.attribute, "heading" => self.heading,
            "emphasis" => self.emphasis, "punctuation" => self.punctuation, "invalid" => self.invalid,
            "inserted" => return t.added, "deleted" => return t.deleted, "changed" => return t.modified,
            _ => return t.text,
        })
    }
}

/// The first is the default, and the base of dark custom themes.
const BUILT_IN: [(&str, bool, Ui, Syntax); 6] = [
    // Slate blue with warm accents, after Sublime Text's Mariana.
    ("Relay Mariana", true,
        Ui { editor: 0x303841, chrome: 0x232a32, sidebar: 0x283039, raised: 0x3a4550, border: 0x1b2026, text: 0xd8dee9, muted: 0x9ca7b6, faint: 0x6b7786, accent: 0x8fb4d9,
            hover: 0x333d48, selected: 0x40505f, selection: 0x4c6178, line: 0x374049, caret: 0xf9ae58, find: 0x66582f, added: 0x99c794, modified: 0xf0b866, deleted: 0xf2777d, blue: 0x73aee6, magenta: 0xcf9fcf, cyan: 0x66bdbd },
        Syntax { comment: 0x929dac, string: 0x99c794, escape: 0x66bdbd, number: 0xf9ae58, keyword: 0xcf9fcf, operator: 0xf9906f, types: 0x74c0d8, function: 0x73aee6, parameter: 0xf3c088, tag: 0xf2777d, attribute: 0xc9a6dc, heading: 0x73aee6, emphasis: 0xf3d28e, punctuation: 0xabb6c4, invalid: 0xff7a80 }),
    // Warm charcoal with vivid colours.
    ("Relay Monokai", true,
        Ui { editor: 0x272822, chrome: 0x1b1c17, sidebar: 0x20211b, raised: 0x36372e, border: 0x12130e, text: 0xf4f4ec, muted: 0xaaa692, faint: 0x716e5d, accent: 0xa6d84a,
            hover: 0x2f3028, selected: 0x45463a, selection: 0x565844, line: 0x30312a, caret: 0xf8f8f0, find: 0x6d5a18, added: 0xa6e22e, modified: 0xfd9f34, deleted: 0xff6188, blue: 0x66d9ef, magenta: 0xb893ff, cyan: 0x78dce8 },
        Syntax { comment: 0x938f79, string: 0xe6db74, escape: 0xb893ff, number: 0xb893ff, keyword: 0xff5c93, operator: 0xff5c93, types: 0x66d9ef, function: 0xa6e22e, parameter: 0xfd9f34, tag: 0xff5c93, attribute: 0xa6e22e, heading: 0xa6e22e, emphasis: 0xe6db74, punctuation: 0xc6c4b4, invalid: 0xff7b9c }),
    // Cool polar blues.
    ("Relay Nord", true,
        Ui { editor: 0x2e3440, chrome: 0x22262f, sidebar: 0x282d38, raised: 0x3b4252, border: 0x1a1d24, text: 0xdfe4ed, muted: 0xa0abbd, faint: 0x6a768d, accent: 0x88c0d0,
            hover: 0x333a48, selected: 0x434d61, selection: 0x4c5d78, line: 0x353c4a, caret: 0xeceff4, find: 0x625a38, added: 0xa3be8c, modified: 0xebcb8b, deleted: 0xe88a93, blue: 0x8caed1, magenta: 0xc9a3c3, cyan: 0x88c0d0 },
        Syntax { comment: 0x929eb3, string: 0xa3be8c, escape: 0xebcb8b, number: 0xc9a3c3, keyword: 0x8caed1, operator: 0x9fbbd9, types: 0x8fbcbb, function: 0x88c0d0, parameter: 0xe3cfae, tag: 0x8caed1, attribute: 0x8fbcbb, heading: 0x88c0d0, emphasis: 0xebcb8b, punctuation: 0xadb7c7, invalid: 0xf0949c }),
    // Near-black blue for dark rooms and OLED screens.
    ("Relay Midnight", true,
        Ui { editor: 0x0b0f1a, chrome: 0x05070d, sidebar: 0x080b14, raised: 0x161d2e, border: 0x1a2236, text: 0xcdd6ea, muted: 0x8793b2, faint: 0x515d7a, accent: 0x7aa2f7,
            hover: 0x11182a, selected: 0x1d2946, selection: 0x294075, line: 0x111728, caret: 0x9ec1ff, find: 0x5a4a16, added: 0x7fd6a0, modified: 0xe8c170, deleted: 0xf2778a, blue: 0x7aa2f7, magenta: 0xb99bf8, cyan: 0x6fd6d0 },
        Syntax { comment: 0x7582a1, string: 0x9ece8a, escape: 0x6fd6d0, number: 0xffae7a, keyword: 0xb99bf8, operator: 0x7dcfff, types: 0x5fd0e0, function: 0x7aa2f7, parameter: 0xe6c384, tag: 0xf2778a, attribute: 0x89c8f0, heading: 0x7aa2f7, emphasis: 0xe8c170, punctuation: 0x929fbd, invalid: 0xff8597 }),
    // Neutral greys; colour only where it carries meaning.
    ("Relay Graphite", true,
        Ui { editor: 0x1c1c1e, chrome: 0x131314, sidebar: 0x171719, raised: 0x2a2a2d, border: 0x0b0b0c, text: 0xdcdcde, muted: 0x9a9a9f, faint: 0x626267, accent: 0xa9b8c9,
            hover: 0x232326, selected: 0x36363b, selection: 0x434b56, line: 0x232326, caret: 0xf0f0f2, find: 0x5c5227, added: 0x96c296, modified: 0xd9b674, deleted: 0xe58a86, blue: 0x9db6d3, magenta: 0xc3abcb, cyan: 0x9fc4c2 },
        Syntax { comment: 0x85858b, string: 0xaec4a0, escape: 0x9fc4c2, number: 0xd8b08a, keyword: 0x9db6d3, operator: 0xb9b9be, types: 0xcfc29d, function: 0xf2f2f4, parameter: 0xd4c4b4, tag: 0xd6a19b, attribute: 0x9db6d3, heading: 0xf2f2f4, emphasis: 0xdccb9e, punctuation: 0xa6a6ab, invalid: 0xf09a96 }),
    // Paper white with ink colours.
    ("Relay Light", false,
        Ui { editor: 0xfcfcfd, chrome: 0xe6eaee, sidebar: 0xf0f3f6, raised: 0xffffff, border: 0xccd3db, text: 0x262d36, muted: 0x566270, faint: 0x8f9ba8, accent: 0x336699,
            hover: 0xdfe5eb, selected: 0xcfdae6, selection: 0xbcd6f0, line: 0xf1f4f8, caret: 0x1b5fa8, find: 0xfbe08c, added: 0x2b7a2f, modified: 0x9a5b00, deleted: 0xc02a37, blue: 0x1d5fb0, magenta: 0x8a37a4, cyan: 0x0a746f },
        Syntax { comment: 0x66717e, string: 0x2b7527, escape: 0x0a746f, number: 0xa34b00, keyword: 0x8a37a4, operator: 0x2f5d7b, types: 0x7d5900, function: 0x1d5fb0, parameter: 0x7b4d28, tag: 0xb32938, attribute: 0x15657b, heading: 0x1b5aa0, emphasis: 0x755600, punctuation: 0x525d69, invalid: 0xc01d2a }),
];

#[derive(Deserialize)]
struct File { name: String, dark: bool, #[serde(default)] colors: BTreeMap<String, Rgb>, #[serde(default)] syntax: BTreeMap<String, Rgb> }

impl Theme {
    fn from_file(f: File) -> Self {
        let (_, dark, ui, syntax) = BUILT_IN.iter().find(|b| b.1 == f.dark).unwrap();
        let mut t = Self::built(&f.name, *dark, ui, syntax);
        f.colors.iter().for_each(|(k, c)| t.set(k, c.0));
        for (i, (n, _)) in STYLES.iter().enumerate() {
            // Styles that follow an interface colour follow the changed one too.
            t.syntax[i] = f.syntax.get(*n).map_or_else(|| syntax.color(n, &t), |c| c.0);
        }
        t
    }

    /// Built-in themes, then those of the user.
    pub fn all(dir: &Path) -> Vec<Theme> {
        let mut v: Vec<Theme> = BUILT_IN.iter().map(|(n, d, u, s)| Self::built(n, *d, u, s)).collect();
        for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            match std::fs::read(f.path()).ok().map(|b| serde_json::from_slice::<File>(&b)) {
                Some(Ok(f)) => { let t = Self::from_file(f); v.retain(|x| x.name != t.name); v.push(t); }
                Some(Err(e)) => log::warn!("theme {}: {e}", f.path().display()),
                None => {}
            }
        }
        v
    }

    /// The colour of a highlight style by name.
    pub fn style(&self, name: &str) -> Color32 { STYLES.iter().position(|s| s.0 == name).map_or(self.text, |i| self.syntax[i]) }

    /// The sixteen basic terminal colours.
    pub fn ansi(&self, i: u8) -> Color32 {
        let c = match i & 7 {
            0 => if self.dark { self.faint } else { self.text },
            1 => self.deleted, 2 => self.added, 3 => self.modified, 4 => self.blue, 5 => self.magenta, 6 => self.cyan,
            _ => if self.dark { self.text } else { self.muted },
        };
        match i { 0..8 => c, 8 => self.muted, 15 => self.text, _ => c.lerp_to_gamma(self.text, 0.25) }
    }

    /// A miniature of the interface in this theme.
    pub fn sample(&self, p: &egui::Painter, r: egui::Rect) {
        let q = p.with_clip_rect(r.intersect(p.clip_rect()));
        let (w, h) = (r.width(), r.height());
        let part = |x: f32, y: f32, dx: f32, dy: f32| egui::Rect::from_min_size(r.min + egui::vec2(x * w, y * h), egui::vec2(dx * w, dy * h));
        q.rect_filled(r, 4.0, self.editor);
        q.rect_filled(part(0.0, 0.0, 1.0, 0.18), CornerRadius { nw: 4, ne: 4, sw: 0, se: 0 }, self.chrome);
        q.rect_filled(part(0.0, 0.18, 0.24, 0.82), CornerRadius { nw: 0, ne: 0, sw: 4, se: 0 }, self.sidebar);
        q.rect_filled(part(0.0, 0.36, 0.24, 0.14), 0.0, self.selected);
        q.rect_filled(part(0.24, 0.0, 0.2, 0.18), 0.0, self.editor);
        for (i, len) in [0.12, 0.14, 0.1].into_iter().enumerate() { q.rect_filled(part(0.04, 0.27 + i as f32 * 0.16, len, 0.035), 1.0, self.muted); }
        let style = |n: &str| self.style(n);
        let lines: [&[(f32, Color32)]; 4] = [&[(0.09, style("keyword")), (0.14, style("function")), (0.08, style("punctuation"))], &[(0.0, self.text), (0.12, self.text), (0.2, style("string"))],
            &[(0.0, self.text), (0.08, style("type")), (0.1, style("number")), (0.06, style("operator"))], &[(0.3, style("comment"))]];
        for (i, l) in lines.iter().enumerate() {
            let mut x = 0.3 + if i == 1 || i == 2 { 0.05 } else { 0.0 };
            for (len, c) in l.iter().filter(|l| l.0 > 0.0) { q.rect_filled(part(x, 0.32 + i as f32 * 0.15, *len, 0.05), 1.0, *c); x += len + 0.025; }
        }
        p.rect_stroke(r, 4.0, Stroke::new(1.0, self.border.lerp_to_gamma(self.muted, 0.35)), egui::StrokeKind::Inside);
    }

    pub fn apply(&self, ctx: &egui::Context) {
        ctx.set_theme(if self.dark { egui::Theme::Dark } else { egui::Theme::Light });
        let mut v = if self.dark { Visuals::dark() } else { Visuals::light() };
        v.panel_fill = self.chrome;
        v.window_fill = self.raised;
        v.window_stroke = Stroke::new(1.0, self.border);
        v.extreme_bg_color = self.editor;
        v.faint_bg_color = self.line;
        v.override_text_color = Some(self.text);
        v.hyperlink_color = self.accent;
        v.selection.bg_fill = self.selection;
        v.selection.stroke = Stroke::new(1.0, self.text);
        v.window_corner_radius = CornerRadius::same(6);
        v.menu_corner_radius = CornerRadius::same(4);
        let w = &mut v.widgets;
        for (s, bg) in [(&mut w.inactive, self.selected), (&mut w.hovered, self.selection), (&mut w.active, self.selection), (&mut w.open, self.selected)] {
            s.weak_bg_fill = bg;
            s.bg_fill = bg;
            s.bg_stroke = Stroke::NONE;
            s.expansion = 0.0;
            s.corner_radius = CornerRadius::same(3);
            s.fg_stroke = Stroke::new(1.0, self.text);
        }
        w.noninteractive.bg_stroke = Stroke::new(1.0, self.border);
        w.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
        ctx.all_styles_mut(|s| {
            s.visuals = v.clone();
            s.animation_time = 0.0;
            s.spacing.item_spacing = egui::vec2(6.0, 4.0);
            s.spacing.button_padding = egui::vec2(8.0, 3.0);
            s.spacing.interact_size.y = 20.0;
            s.interaction.selectable_labels = false;
            s.interaction.tooltip_delay = 0.35;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Contrast ratio as defined by WCAG.
    fn contrast(a: Color32, b: Color32) -> f32 {
        let l = |c: Color32| { let c = egui::Rgba::from(c); 0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b() };
        let (a, b) = (l(a), l(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn everything_is_readable_in_every_theme() {
        for t in Theme::all(Path::new("/nonexistent")) {
            let mut bad = Vec::new();
            let mut need = |what: &str, fg: Color32, bg: Color32, min: f32| { let c = contrast(fg, bg); if c < min { bad.push(format!("{what}: {c:.2} < {min}")); } };
            for (n, bg) in [("editor", t.editor), ("chrome", t.chrome), ("sidebar", t.sidebar), ("raised", t.raised), ("selected", t.selected), ("hover", t.hover), ("line", t.line)] { need(&format!("text on {n}"), t.text, bg, 7.0 - if n == "selected" { 1.0 } else { 0.0 }); }
            need("selected text", t.text, t.selection, 4.5);
            need("found text", t.text, t.find, 4.5);
            for (n, bg) in [("chrome", t.chrome), ("sidebar", t.sidebar), ("raised", t.raised), ("editor", t.editor)] {
                need(&format!("muted on {n}"), t.muted, bg, 4.0);
                for (s, c) in [("added", t.added), ("modified", t.modified), ("deleted", t.deleted), ("accent", t.accent)] { need(&format!("{s} on {n}"), c, bg, 3.0); }
            }
            for (i, (n, _)) in STYLES.iter().enumerate() { need(n, t.syntax[i], t.editor, 4.3); }
            for i in 0..16 { need(&format!("terminal {i}"), t.ansi(i), t.editor, 2.5); }
            // States must be visible at all.
            for (n, a, b) in [("selection", t.selection, t.editor), ("selected", t.selected, t.sidebar)] { need(n, a, b, 1.25); }
            for (n, a, b) in [("hover", t.hover, t.sidebar), ("line", t.line, t.editor)] { need(n, a, b, 1.04); }
            assert!(bad.is_empty(), "{}: {bad:#?}", t.name);
        }
    }

    #[test]
    fn custom_themes_extend_a_built_in_one() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("mine.json"), r##"{"name": "Mine", "dark": true, "colors": {"editor": "#101010", "added": "#00ff00"}, "syntax": {"string": "#ffff00"}}"##).unwrap();
        std::fs::write(d.path().join("broken.json"), "{").unwrap();
        let v = Theme::all(d.path());
        assert_eq!(v.len(), BUILT_IN.len() + 1);
        let (m, base) = (v.last().unwrap(), &v[0]);
        assert_eq!((m.editor, m.chrome), (rgb(0x101010), base.chrome));
        assert_eq!((m.style("string"), m.style("inserted"), m.style("keyword")), (rgb(0xffff00), rgb(0x00ff00), base.style("keyword")));
    }
}
