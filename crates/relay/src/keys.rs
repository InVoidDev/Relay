//! Commands and their keyboard shortcuts.

use egui::{Key, Modifiers};
use std::collections::{BTreeMap, HashMap};

macro_rules! commands {
    ($($id:ident $key:literal $title:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Cmd { $($id),* }
        impl Cmd {
            pub const ALL: &'static [Cmd] = &[$(Cmd::$id),*];
            pub fn name(self) -> &'static str { match self { $(Cmd::$id => stringify!($id)),* } }
            pub fn title(self) -> &'static str { match self { $(Cmd::$id => $title),* } }
            /// `Mod` is Ctrl, or Cmd on macOS. Alternatives are separated by spaces.
            fn default_keys(self) -> &'static str { match self { $(Cmd::$id => $key),* } }
        }
    };
}

commands! {
    NewFile "Mod+N" "File: New File",
    OpenFile "Mod+O" "File: Open File…",
    OpenFolder "" "File: Open Folder…",
    Save "Mod+S" "File: Save",
    SaveAs "Mod+Shift+S" "File: Save As…",
    SaveAll "" "File: Save All",
    CloseTab "Mod+W" "File: Close Tab",
    ReopenTab "Mod+Shift+T" "File: Reopen Closed Tab",
    RevertFile "" "File: Revert to Saved",
    LocalHistory "" "File: Local History…",
    Quit "Mod+Q" "File: Quit",
    Undo "Mod+Z" "Edit: Undo",
    Redo "Mod+Shift+Z Mod+Y" "Edit: Redo",
    Indent "Mod+]" "Edit: Indent Lines",
    Unindent "Mod+[" "Edit: Unindent Lines",
    ToggleComment "Mod+/" "Edit: Toggle Comment",
    DuplicateLine "Mod+Shift+D" "Edit: Duplicate",
    DeleteLine "Mod+Shift+K" "Edit: Delete Line",
    JoinLines "Mod+J" "Edit: Join Lines",
    MoveLineUp "Mod+Shift+ArrowUp" "Edit: Move Lines Up",
    MoveLineDown "Mod+Shift+ArrowDown" "Edit: Move Lines Down",
    UpperCase "" "Edit: Upper Case",
    LowerCase "" "Edit: Lower Case",
    SortLines "F9" "Edit: Sort Lines",
    Autocomplete "Mod+Space" "Edit: Autocomplete",
    FoldToggle "Mod+Alt+[" "Edit: Fold or Unfold",
    FoldAll "" "Edit: Fold All",
    UnfoldAll "Mod+Alt+]" "Edit: Unfold All",
    SelectAll "Mod+A" "Selection: Select All",
    SelectWord "Mod+D" "Selection: Add Next Occurrence",
    SelectAllOccurrences "Alt+F3" "Selection: Select All Occurrences",
    SelectLine "Mod+L" "Selection: Expand to Line",
    SelectBrackets "Mod+Shift+M" "Selection: Expand to Brackets",
    SplitLines "Mod+Shift+L" "Selection: Split into Lines",
    AddCaretUp "Alt+Shift+ArrowUp" "Selection: Add Caret Above",
    AddCaretDown "Alt+Shift+ArrowDown" "Selection: Add Caret Below",
    Find "Mod+F" "Find: Find…",
    Replace "Mod+H" "Find: Replace…",
    FindNext "F3" "Find: Next",
    FindPrev "Shift+F3" "Find: Previous",
    FindInFiles "Mod+Shift+F" "Find: Find in Files…",
    ToggleSidebar "Mod+K" "View: Toggle Sidebar",
    ToggleMinimap "" "View: Toggle Minimap",
    ToggleTerminal "Mod+Backtick" "View: Toggle Terminal",
    SplitRight "Alt+Shift+2" "View: Split Right",
    SplitDown "Alt+Shift+8" "View: Split Down",
    ClosePane "Alt+Shift+0" "View: Close Pane",
    SplitClose "Alt+Shift+1" "View: Single Pane",
    FocusNextPane "Mod+Alt+ArrowRight" "View: Focus Next Pane",
    FocusPrevPane "Mod+Alt+ArrowLeft" "View: Focus Previous Pane",
    MoveToNextPane "" "View: Move Tab to Next Pane",
    ZoomIn "Mod+=" "View: Larger Font",
    ZoomOut "Mod+-" "View: Smaller Font",
    ZoomReset "Mod+0" "View: Reset Font Size",
    TogglePreview "Mod+Shift+V" "View: Toggle Preview",
    SetSyntax "" "View: Set Syntax…",
    QuickOpen "Mod+P" "Goto: Quick Open…",
    CommandPalette "Mod+Shift+P" "Tools: Command Palette…",
    GotoLine "Mod+G" "Goto: Line…",
    GotoSymbol "Mod+R" "Goto: Symbol…",
    NextTab "Ctrl+Tab Mod+PageDown" "Goto: Next Tab",
    PrevTab "Ctrl+Shift+Tab Mod+PageUp" "Goto: Previous Tab",
    MatchBracket "Mod+M" "Goto: Matching Bracket",
    NextChange "Alt+F5" "Goto: Next Change",
    PrevChange "Alt+Shift+F5" "Goto: Previous Change",
    RevealInSidebar "" "Goto: Reveal in Sidebar",
    Build "Mod+B" "Tools: Build or Run",
    BuildSelect "Mod+Shift+B" "Tools: Build With…",
    BuildCancel "Mod+Shift+C" "Tools: Cancel Build",
    ToggleBuildOutput "" "Tools: Toggle Build Output",
    NewTerminal "Mod+Shift+Backtick" "Tools: New Terminal…",
    GitDiff "" "Git: Show Changes in File",
    GitRevertFile "" "Git: Revert File to Last Commit…",
    GitStage "" "Git: Stage File",
    GitUnstage "" "Git: Unstage File",
    GitCommit "" "Git: Commit Staged Changes…",
    GitPull "" "Git: Pull",
    GitPush "" "Git: Push",
    GitCheckout "" "Git: Switch Branch…",
    GitLog "" "Git: Show Log",
    ResolveConflict "" "Merge: Resolve Conflict",
    AddFolder "" "Project: Add Folder to Workspace…",
    NewWorkspace "" "Project: New Workspace…",
    SwitchWorkspace "Mod+Alt+P" "Project: Switch Workspace…",
    RenameWorkspace "" "Project: Rename Workspace…",
    DeleteWorkspace "" "Project: Delete Workspace…",
    Servers "" "Preferences: SSH Servers…",
    Vault "" "Preferences: Vault…",
    LockVault "" "Preferences: Lock Vault",
    ConnectServer "" "SSH: Connect to Server…",
    ImportSshConfig "" "SSH: Import ~/.ssh/config",
    Settings "Mod+Comma" "Preferences: Settings…",
    KeyBindings "" "Preferences: Key Bindings…",
    Theme "" "Preferences: Theme…",
    About "" "Help: About Relay",
}

pub type Chord = (Modifiers, Key);

fn parse_key(s: &str) -> Option<Key> {
    Some(match s {
        "=" => Key::Equals, "-" => Key::Minus, "[" => Key::OpenBracket, "]" => Key::CloseBracket, "/" => Key::Slash,
        "`" => Key::Backtick, "," => Key::Comma, "." => Key::Period, ";" => Key::Semicolon, "\\" => Key::Backslash,
        s if s.len() == 1 => Key::from_name(&s.to_uppercase())?,
        s => Key::from_name(s)?,
    })
}

pub fn parse(s: &str) -> Option<Chord> {
    let mut m = Modifiers::NONE;
    let mut parts: Vec<&str> = s.split('+').map(str::trim).collect();
    let key = parse_key(parts.pop()?)?;
    for p in parts {
        match p.to_lowercase().as_str() {
            "mod" => if cfg!(target_os = "macos") { m.mac_cmd = true; m.command = true } else { m.ctrl = true; m.command = true },
            "ctrl" => { m.ctrl = true; if !cfg!(target_os = "macos") { m.command = true } }
            "cmd" => { m.mac_cmd = true; m.command = true }
            "alt" | "option" => m.alt = true,
            "shift" => m.shift = true,
            _ => return None,
        }
    }
    Some((m, key))
}

pub fn display(s: &str) -> String {
    let first = s.split(' ').next().unwrap_or("");
    if cfg!(target_os = "macos") {
        first.replace("Mod+", "⌘").replace("Shift+", "⇧").replace("Alt+", "⌥").replace("Ctrl+", "⌃")
    } else {
        first.replace("Mod", "Ctrl")
    }.replace("Arrow", "").replace("Backtick", "`").replace("Comma", ",")
}

pub struct Keymap {
    map: HashMap<Chord, Cmd>,
    text: HashMap<Cmd, String>,
}

impl Keymap {
    /// Defaults with the user's overrides. An empty override unbinds.
    pub fn new(user: &BTreeMap<String, String>) -> (Self, Vec<String>) {
        let mut k = Self { map: HashMap::new(), text: HashMap::new() };
        let mut errors = Vec::new();
        for c in Cmd::ALL { if !user.contains_key(c.name()) { k.bind(*c, c.default_keys(), &mut errors); } }
        for (n, keys) in user {
            match Cmd::ALL.iter().find(|c| c.name() == n) {
                Some(c) => k.bind(*c, keys, &mut errors),
                None => errors.push(format!("unknown command {n}")),
            }
        }
        (k, errors)
    }
    fn bind(&mut self, c: Cmd, keys: &str, errors: &mut Vec<String>) {
        for s in keys.split_whitespace() {
            match parse(s) { Some(x) => drop(self.map.insert(x, c)), None => errors.push(format!("cannot understand shortcut {s}")) }
        }
        if !keys.trim().is_empty() { self.text.insert(c, keys.trim().into()); }
    }
    pub fn get(&self, m: Modifiers, k: Key) -> Option<Cmd> { self.map.get(&(m, k)).copied() }
    pub fn raw(&self, c: Cmd) -> &str { self.text.get(&c).map_or("", |s| s) }
    pub fn label(&self, c: Cmd) -> String { display(self.raw(c)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_are_valid_and_unique() {
        let (k, e) = Keymap::new(&BTreeMap::new());
        assert!(e.is_empty(), "{e:?}");
        let n: usize = Cmd::ALL.iter().map(|c| c.default_keys().split_whitespace().count()).sum();
        assert_eq!(k.map.len(), n, "two commands share a shortcut");
        assert_eq!(k.get(parse("Mod+Shift+P").unwrap().0, Key::P), Some(Cmd::CommandPalette));
    }
    #[test]
    fn overrides() {
        let (k, e) = Keymap::new(&[("Build".into(), "F7".into()), ("Find".into(), "".into()), ("X".into(), "F1".into())].into());
        assert_eq!((k.get(Modifiers::NONE, Key::F7), e.len()), (Some(Cmd::Build), 1));
        assert_eq!(k.get(parse("Mod+F").unwrap().0, Key::F), None);
    }
}
