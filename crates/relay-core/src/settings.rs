//! User preferences.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoSave {
    Off,
    /// After typing pauses.
    Delay,
    /// When the window or tab loses focus.
    FocusChange,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: String,
    /// Font family name or file path; empty for the built-in font.
    pub font: String,
    pub font_size: f32,
    pub line_height: f32,
    pub ui_scale: f32,
    pub line_numbers: bool,
    pub minimap: bool,
    pub highlight_line: bool,
    pub show_whitespace: bool,
    /// Panels slide, and buttons light up gradually.
    pub animations: bool,
    pub auto_pair: bool,
    pub autocomplete: bool,
    pub tab_width: usize,
    pub use_tabs: bool,
    pub detect_indentation: bool,
    pub trim_on_save: bool,
    pub final_newline: bool,
    pub default_encoding: String,
    pub auto_save: AutoSave,
    pub auto_save_delay_ms: u64,
    pub restore_session: bool,
    pub reconnect_at_startup: bool,
    pub show_hidden: bool,
    /// Directory names skipped by search and Quick Open.
    pub exclude: Vec<String>,
    pub terminal_shell: String,
    pub terminal_font_size: f32,
    pub terminal_scrollback: usize,
    /// Before a shell that still runs is closed.
    pub ask_before_closing_shell: bool,
    pub monitoring: bool,
    pub monitor_interval_s: u64,
    /// Keep earlier versions of saved files on this computer.
    pub local_history: bool,
    pub history_versions: usize,
    pub history_days: u64,
    pub max_file_mb: u64,
    /// Minutes of inactivity before the vault locks; 0 never locks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vault_autolock_minutes: Option<u64>,
    /// The same in earlier versions, whose files say 0 without anyone having
    /// chosen that.
    #[serde(skip_serializing_if = "is_zero")]
    pub vault_lock_minutes: u64,
    pub vault_keychain: bool,
    /// Program that runs HTML previews; empty to look for one.
    pub preview_browser: String,
    /// Command name to shortcut, overriding the defaults.
    pub keys: BTreeMap<String, String>,
    pub build_systems: Vec<crate::build::BuildSystem>,
    /// Trigger to body, with `$1`, `${2:text}` and `$0` stops.
    pub snippets: Vec<Snippet>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Snippet {
    pub trigger: String,
    /// Syntax name; empty for all.
    pub syntax: String,
    pub body: String,
}

fn is_zero(n: &u64) -> bool { *n == 0 }

impl Settings {
    /// Minutes of inactivity before the vault locks; 0 never locks.
    pub fn autolock(&self) -> u64 { self.vault_autolock_minutes.unwrap_or(if self.vault_lock_minutes > 0 { self.vault_lock_minutes } else { 30 }) }
}

impl Default for Settings {
    fn default() -> Self {
        let sn = |s: &str, t: &str, b: &str| Snippet { trigger: t.into(), syntax: s.into(), body: b.into() };
        Self {
            theme: "Relay Mariana".into(), font: String::new(), font_size: 13.0, line_height: 1.45, ui_scale: 1.0,
            line_numbers: true, minimap: true, highlight_line: true, show_whitespace: false, animations: true, auto_pair: true, autocomplete: true,
            tab_width: 4, use_tabs: false, detect_indentation: true, trim_on_save: false, final_newline: false,
            default_encoding: "UTF-8".into(), auto_save: AutoSave::Off, auto_save_delay_ms: 1500,
            restore_session: true, reconnect_at_startup: true, show_hidden: true,
            exclude: [".git", "node_modules", "target", "__pycache__", ".venv", ".svn", ".hg", ".cache", "dist"].map(String::from).into(),
            terminal_shell: String::new(), terminal_font_size: 13.0, terminal_scrollback: 10_000, ask_before_closing_shell: true,
            monitoring: true, monitor_interval_s: 5, local_history: true, history_versions: 50, history_days: 30, max_file_mb: 256,
            vault_autolock_minutes: None, vault_lock_minutes: 0, vault_keychain: false, preview_browser: String::new(), keys: BTreeMap::new(), build_systems: Vec::new(),
            snippets: vec![
                sn("Rust", "fn", "fn ${1:name}($2) {\n\t$0\n}"),
                sn("Rust", "test", "#[test]\nfn ${1:name}() {\n\t$0\n}"),
                sn("Python", "def", "def ${1:name}($2):\n\t$0"),
                sn("Python", "main", "if __name__ == \"__main__\":\n\t${0:main()}"),
                sn("JavaScript", "fn", "function ${1:name}($2) {\n\t$0\n}"),
                sn("HTML", "html", "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n\t<meta charset=\"utf-8\">\n\t<title>$1</title>\n</head>\n<body>\n\t$0\n</body>\n</html>"),
            ],
        }
    }
}

/// Expands a snippet body into text and tab stops, in visiting order.
pub fn expand_snippet(body: &str, indent: &str, unit: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let mut out = String::new();
    let mut n = 0;
    let mut stops: Vec<(u32, std::ops::Range<usize>)> = Vec::new();
    let mut it = body.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' if it.peek() == Some(&'$') => { out.push('$'); it.next(); n += 1; }
            '$' if it.peek().is_some_and(|c| c.is_ascii_digit()) => {
                stops.push((it.next().unwrap().to_digit(10).unwrap(), n..n));
            }
            '$' if it.peek() == Some(&'{') => {
                it.next();
                let inner: String = it.by_ref().take_while(|c| *c != '}').collect();
                let (num, text) = inner.split_once(':').unwrap_or((&inner, ""));
                let len = text.chars().count();
                stops.push((num.parse().unwrap_or(0), n..n + len));
                out.push_str(text);
                n += len;
            }
            '\n' => { out.push('\n'); out.push_str(indent); n += 1 + indent.chars().count(); }
            '\t' => { out.push_str(unit); n += unit.chars().count(); }
            c => { out.push(c); n += 1; }
        }
    }
    stops.sort_by_key(|(k, _)| if *k == 0 { u32::MAX } else { *k });
    let mut stops: Vec<_> = stops.into_iter().map(|s| s.1).collect();
    if stops.is_empty() { stops.push(n..n) }
    (out, stops)
}

#[cfg(test)]
mod tests {
    #[test]
    fn snippets() {
        let (t, s) = super::expand_snippet("fn ${1:name}($2) {\n\t$0\n}", "  ", "    ");
        assert_eq!(t, "fn name() {\n      \n  }");
        assert_eq!(s, [3..7, 8..8, 18..18]);
    }
    #[test]
    fn old_settings_files_still_load() {
        let s: super::Settings = serde_json::from_str("{\"font_size\": 20, \"unknown\": 1}").unwrap();
        assert_eq!(s.font_size, 20.0);
        assert!(s.minimap);
        let lock = |t: &str| serde_json::from_str::<super::Settings>(t).unwrap().autolock();
        assert_eq!([lock("{}"), lock("{\"vault_lock_minutes\":0}"), lock("{\"vault_lock_minutes\":5}"), lock("{\"vault_lock_minutes\":5,\"vault_autolock_minutes\":0}")], [30, 30, 5, 0]);
    }
}
