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
    ($($f:ident = $dark:literal / $light:literal),* $(,)?) => {
        #[derive(Clone, Debug)]
        pub struct Theme {
            pub name: String,
            pub dark: bool,
            $(pub $f: Color32,)*
            /// Indexed by highlight style.
            pub syntax: Vec<Color32>,
        }
        #[derive(Deserialize)]
        struct File { name: String, dark: bool, #[serde(default)] colors: BTreeMap<String, Rgb>, #[serde(default)] syntax: BTreeMap<String, Rgb> }
        impl Theme {
            fn base(name: &str, dark: bool) -> Self {
                let c = |d: u32, l: u32| { let v = if dark { d } else { l }; Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8) };
                let mut t = Self { name: name.into(), dark, $($f: c($dark, $light),)* syntax: Vec::new() };
                t.syntax = STYLES.iter().map(|(n, _)| syntax_color(n, dark)).collect();
                t.syntax[0] = t.text;
                t
            }
            fn set(&mut self, k: &str, v: Color32) { match k { $(stringify!($f) => self.$f = v,)* _ => {} } }
        }
    };
}

theme! {
    editor = 0x1e252d / 0xfbfcfd,
    chrome = 0x171c22 / 0xe9edf1,
    sidebar = 0x1a2027 / 0xf0f3f6,
    raised = 0x28313b / 0xffffff,
    border = 0x10141a / 0xd2d9e0,
    text = 0xd5dce5 / 0x2b333c,
    muted = 0x7b8898 / 0x6d7986,
    faint = 0x4a5563 / 0xa9b3be,
    accent = 0x8095ad / 0x4f6d8f,
    hover = 0x242c35 / 0xe1e7ed,
    selected = 0x2e3945 / 0xd3dce6,
    selection = 0x37495d / 0xc4d7eb,
    line = 0x232b34 / 0xf1f4f7,
    caret = 0xf2c06b / 0x1f4f82,
    find = 0x5b5333 / 0xfbe7a1,
    added = 0x8cc07c / 0x3f8f3a,
    modified = 0xe2b45f / 0xc17d10,
    deleted = 0xe06c75 / 0xc9333f,
}

fn syntax_color(n: &str, dark: bool) -> Color32 {
    let (d, l) = match n {
        "comment" => (0x67768a, 0x8a95a1),
        "string" | "inserted" => (0x9fc58b, 0x3d7d2f),
        "escape" => (0x7cc5c1, 0x15807c),
        "number" | "constant" => (0xe0a478, 0xb05a14),
        "keyword" => (0xc296cf, 0x8a3fa0),
        "operator" => (0x8fb7cf, 0x3b6e8c),
        "type" => (0xe3c27a, 0x9a6a00),
        "function" | "link" => (0x7fb1e3, 0x1f63b0),
        "parameter" => (0xe6c9a5, 0x8a5a2b),
        "tag" | "deleted" => (0xe07f86, 0xc0323e),
        "attribute" => (0x8fc1d6, 0x1a7391),
        "heading" => (0x8ec3ee, 0x1b5fa8),
        "emphasis" | "changed" => (0xe6cf95, 0x8a6400),
        "punctuation" => (0x97a4b3, 0x5c6874),
        "invalid" => (0xff7b72, 0xd1242f),
        _ => (0xd5dce5, 0x2b333c),
    };
    let v: u32 = if dark { d } else { l };
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Theme {
    pub fn all(dir: &Path) -> Vec<Theme> {
        let mut v = vec![Self::base("Relay Dark", true), Self::base("Relay Light", false)];
        let mut m = Self::base("Relay Midnight", true);
        for (k, c) in [("editor", 0x0f1318), ("chrome", 0x0a0d11), ("sidebar", 0x0c1014), ("border", 0x050709), ("line", 0x151a21),
            ("hover", 0x171d24), ("selected", 0x1f2832), ("raised", 0x1a212a)] {
            m.set(k, Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8));
        }
        v.push(m);
        for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let parsed = std::fs::read(f.path()).ok().map(|b| serde_json::from_slice::<File>(&b));
            match parsed {
                Some(Ok(f)) => {
                    let mut t = Self::base(&f.name, f.dark);
                    f.colors.iter().for_each(|(k, c)| t.set(k, c.0));
                    t.syntax[0] = t.text;
                    for (i, (n, _)) in STYLES.iter().enumerate() { if let Some(c) = f.syntax.get(*n) { t.syntax[i] = c.0; } }
                    v.push(t);
                }
                Some(Err(e)) => log::warn!("theme {}: {e}", f.path().display()),
                None => {}
            }
        }
        v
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
