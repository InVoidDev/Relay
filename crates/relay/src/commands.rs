//! What each command does.

use crate::app::{App, TabKind};
use crate::dialogs::{Browse, Dialog, Purpose};
use crate::editor;
use crate::find::{FindBar, SearchTab};
use crate::keys::Cmd;
use crate::merge_view::DiffTab;
use crate::palette::{Entry, Mode, Palette};
use relay_core::buffer::Sel;
use relay_core::ssh::HostProfile;
use relay_core::{Location, MachineId, git, highlight, text};

pub fn run(a: &mut App, c: Cmd) {
    use Cmd::*;
    match c {
        NewFile => a.new_file(),
        OpenFile => { let d = here(a); a.dialogs.push(Dialog::Browse(Browse::many(Purpose::File, d, Box::new(|a, l| a.open_here(l))))); a.browse_refresh(); }
        AddFolder => { let d = here(a); a.browse_folder(d); }
        Save => if let Some(d) = a.doc_id() { a.save(d) },
        SaveAs => if let Some(d) = a.doc_id() { a.save_as(d) },
        SaveAll => for id in a.docs.iter().filter(|d| d.1.d.dirty() && d.1.d.location.is_some()).map(|d| *d.0).collect::<Vec<_>>() { a.save(id) },
        CloseTab => { let (p, i) = (a.pane, a.panes[a.pane].active); a.close_tab(p, i) }
        ReopenTab => crate::app::reopen_closed(a),
        RevertFile => if let Some(d) = a.doc_mut() {
            let t = d.d.base_text.to_string();
            d.d.buffer.set_text(&t);
            let r = d.d.buffer.revision();
            d.d.buffer.mark_saved(r);
            d.d.pending = None;
        },
        LocalHistory => local_history(a),
        Quit => a.quit(),
        Undo => a.edit(|b| { b.undo(); }),
        Redo => a.edit(|b| { b.redo(); }),
        Indent => a.edit(|b| b.indent_lines()),
        Unindent => a.edit(|b| b.unindent_lines()),
        ToggleComment => if let Some(t) = a.doc().map(|d| highlight::line_comment(&d.d.syntax)) {
            match t { Some(t) => a.edit(|b| b.toggle_comment(t)), None => a.note("This syntax has no line comments") }
        },
        DuplicateLine => a.edit(|b| b.duplicate()),
        DeleteLine => a.edit(|b| b.delete_lines()),
        JoinLines => a.edit(|b| b.join_lines()),
        MoveLineUp => a.edit(|b| b.move_lines(false)),
        MoveLineDown => a.edit(|b| b.move_lines(true)),
        UpperCase => a.edit(|b| b.transform(str::to_uppercase)),
        LowerCase => a.edit(|b| b.transform(str::to_lowercase)),
        SortLines => a.edit(|b| {
            let l = b.selected_lines();
            let r = if l.len() > 1 { l[0]..l[l.len() - 1] + 1 } else { 0..b.lines() - usize::from(b.line_text(b.lines() - 1).is_empty()) };
            let mut v: Vec<String> = r.clone().map(|l| b.line_text(l)).collect();
            v.sort();
            let range = b.line_start(r.start)..b.line_end(r.end.max(1) - 1);
            b.edit_keeping_sels(vec![relay_core::buffer::Edit { range, text: v.join("\n") }]);
        }),
        ToggleReadOnly => if let Some(l) = a.location().cloned() { let on = !a.read_only(&l); a.set_read_only(&[l], on); },
        Autocomplete => {
            if a.location().is_some_and(|l| a.read_only(l)) { return; }
            let (theme, settings) = (a.theme.clone(), a.settings.clone());
            let headers = a.doc_id().map(|d| headers(a, d)).unwrap_or_default();
            if let Some((d, v)) = a.both() {
                let o = editor::Options { snippets: &settings.snippets, syntax: &d.d.syntax, headers: &headers, ..plain_options(&theme, &settings) };
                editor::suggest(&d.d.buffer, v, &o, true);
            }
        }
        FoldToggle => if let Some((d, v)) = a.both() { v.toggle_fold_around(&mut d.d.buffer) },
        FoldAll => if let Some((d, v)) = a.both() { v.fold_all(&d.d.buffer) },
        UnfoldAll => if let Some((_, v)) = a.both() { v.folds.clear() },
        SelectAll => if let Some(d) = a.doc_mut() { let n = d.d.buffer.len(); d.d.buffer.set_sels(vec![Sel::new(0, n)]) },
        SelectWord => a.select(|b| b.select_next_occurrence()),
        SelectAllOccurrences => a.select(|b| b.select_all_occurrences()),
        SelectLine => a.select(|b| b.select_lines()),
        SelectBrackets => a.select(|b| b.select_brackets()),
        SplitLines => a.select(|b| b.split_into_lines()),
        AddCaretUp => a.select(|b| b.add_caret_vertically(false)),
        AddCaretDown => a.select(|b| b.add_caret_vertically(true)),
        Find | FindNext | FindPrev | GotoLine if a.tab().is_some_and(|t| t.viewer().is_some_and(|v| v.is_pdf())) => if let Some(p) = a.tab_mut().and_then(|t| t.viewer_mut()?.pages()) {
            match c { Find => p.find(), GotoLine => p.ask_page(), c => p.find_step(c == FindNext) }
        },
        Find | Replace => {
            let sel = a.doc().map(|d| d.d.buffer.slice(d.d.buffer.main().range())).filter(|s| !s.is_empty() && !s.contains('\n'));
            let f = a.find.get_or_insert_with(FindBar::default);
            if let Some(s) = sel { f.query.text = s; }
            f.replacing |= c == Replace;
            f.focus = true;
            f.stale = true;
        }
        FindNext => crate::find::step(a, true),
        FindPrev => crate::find::step(a, false),
        FindInFiles => {
            let sel = a.doc().map(|d| d.d.buffer.slice(d.d.buffer.main().range())).filter(|s| !s.is_empty() && !s.contains('\n'));
            let open = a.panes.iter().enumerate().find_map(|(p, x)| Some((p, x.tabs.iter().position(|t| matches!(t.kind, TabKind::Search(_)))?)));
            if let Some((p, i)) = open { (a.pane, a.panes[p].active) = (p, i); } else {
                let t = a.new_tab(TabKind::Search(Box::default()));
                a.push_tab(t);
            }
            if let Some(TabKind::Search(s)) = a.tab_mut().map(|t| &mut t.kind) { if let Some(q) = sel { s.query.text = q; } SearchTab::focus(s); }
        }
        ToggleSidebar => a.ws.layout.sidebar ^= true,
        ToggleMinimap => { a.settings.minimap ^= true; a.save_settings(); }
        ToggleTerminal => {
            a.ws.layout.terminal ^= true;
            if a.ws.layout.terminal {
                if a.terms.is_empty() && a.build.is_none() { crate::terminal_view::open(a, MachineId::local(), None); }
                else if let Some(t) = a.terms.get_mut(a.term_active) { t.focus = true; unfocus_editor(a); }
            } else { focus_editor(a); }
        }
        SplitRight | SplitDown => a.split_pane(c == SplitDown),
        ClosePane => { let p = a.pane; a.close_pane(p) }
        SplitClose => a.single_pane(),
        FocusNextPane | FocusPrevPane => { a.pane = a.neighbour(c == FocusNextPane); focus_editor(a); a.on_tab_shown(); }
        MoveToNextPane => a.move_to_next_pane(),
        ZoomIn | ZoomOut | ZoomReset if a.tab().is_some_and(|t| t.viewer().is_some()) => if let Some(v) = a.tab_mut().and_then(|t| t.viewer_mut()) { v.zoom(match c { ZoomIn => Some(1.2), ZoomOut => Some(1.0 / 1.2), _ => None }) },
        ZoomIn | ZoomOut | ZoomReset => {
            let s = &mut a.settings;
            s.font_size = match c { ZoomIn => s.font_size + 1.0, ZoomOut => s.font_size - 1.0, _ => 13.0 }.clamp(7.0, 40.0);
            a.save_settings();
        }
        TogglePreview => {
            let ok = a.doc().is_some_and(|d| crate::preview::supported(&d.d));
            if ok { if let Some(t) = a.tab_mut() { t.preview ^= true; } } else { a.note("Preview is available for Markdown, HTML, SVG and LaTeX"); }
        }
        SetSyntax => {
            let e = highlight::syntax_names().into_iter().map(|n| Entry::new(n, "", move |a: &mut App| if let Some(d) = a.doc_id() { a.set_syntax(d, n) })).collect();
            a.palette = Some(Palette::list("Set syntax", e));
        }
        QuickOpen => { a.palette = Some(Palette::new(Mode::Files)); crate::palette::index(a); }
        CommandPalette => a.palette = Some(Palette::new(Mode::Commands)),
        GotoLine => a.palette = Some(Palette::new(Mode::Line)),
        GotoSymbol => a.palette = Some(Palette::new(Mode::Symbols)),
        NextTab | PrevTab => {
            let p = &mut a.panes[a.pane];
            let n = p.tabs.len();
            if n > 0 { p.active = (p.active + if c == NextTab { 1 } else { n - 1 }) % n; focus_editor(a); a.on_tab_shown(); }
        }
        MatchBracket => a.select(|b| if let Some((_, q)) = b.bracket_pair() { b.set_sels(vec![Sel::caret(q)]) }),
        NextChange | PrevChange => {
            let Some(d) = a.doc() else { return };
            let l = d.d.buffer.line_of(d.d.buffer.main().head);
            let t = if c == NextChange { d.hunks.iter().find(|h| h.lines.start > l) } else { d.hunks.iter().rev().find(|h| h.lines.start < l) };
            if let Some(n) = t.map(|h| h.lines.start) { a.goto_line(n); }
        }
        RevealInSidebar => { a.ws.layout.sidebar = true; a.on_tab_shown(); }
        Build => crate::terminal_view::build(a, false),
        BuildSelect => crate::terminal_view::build(a, true),
        BuildCancel => if let Some(b) = &a.build { b.cancel() },
        ToggleBuildOutput => if a.build.is_some() { a.ws.layout.terminal ^= true; a.term_active = usize::MAX; },
        NewTerminal => { let e = terminal_choices(a, None); a.palette = Some(Palette::list("New terminal on", e)); }
        GitDiff => git_diff(a),
        GitRevertFile => {
            let Some((t, base)) = a.doc().and_then(|d| Some((d.d.title.clone(), d.git_base.clone()?))) else { return a.note("This file is not tracked by Git") };
            if a.doc_id().is_some_and(|d| a.deny_doc(d)) { return; }
            a.confirm("Revert file?", format!("Replace the text of {t} with the last committed version? You can undo this before saving."), "Revert", move |a| a.edit(|b| b.set_text(&base)));
        }
        GitStage => git_file(a, &["add", "--"]),
        GitUnstage => git_file(a, &["reset", "-q", "HEAD", "--"]),
        GitCommit => a.input("Commit staged changes", "Message", "", |a, m| git_run(a, vec!["commit".into(), "-m".into(), m])),
        GitPull => git_run(a, vec!["pull".into(), "--ff-only".into()]),
        GitPush => git_run(a, vec!["push".into()]),
        GitLog => {
            let Some((m, dir)) = repo(a) else { return a.note("Not in a Git repository") };
            let mm = a.engine.machine(&m);
            a.task(async move { git::read(&*mm, &dir, &["log", "--date=short", "--pretty=format:%h  %ad  %an  %s", "-n", "300"]).await }, |a, r| match r {
                Ok(t) => { let e = t.lines().map(|l| { let h = l.split(' ').next().unwrap_or("").to_owned(); Entry::new(l, "", move |a: &mut App| show_commit(a, h)) }).collect(); a.palette = Some(Palette::list("Git log", e)); }
                Err(e) => a.error(e.to_string()),
            });
        }
        GitCheckout => {
            let Some((m, dir)) = repo(a) else { return a.note("Not in a Git repository") };
            let mm = a.engine.machine(&m);
            a.task(async move { git::read(&*mm, &dir, &["branch", "--format=%(refname:short)"]).await }, |a, r| match r {
                Ok(t) => { let e = t.lines().map(|b| { let n = b.to_owned(); Entry::new(b, "", move |a: &mut App| git_run(a, vec!["checkout".into(), n])) }).collect(); a.palette = Some(Palette::list("Switch branch", e)); }
                Err(e) => a.error(e.to_string()),
            });
        }
        ResolveConflict => match a.doc_id().filter(|d| a.docs[d].d.conflict.is_some()) { Some(d) => a.open_merge(d), None => a.note("This document has no conflict") },
        NewWorkspace => a.input("New workspace", "Name", "", |a, name| a.create_workspace(name)),
        SwitchWorkspace => {
            let e = a.spaces.clone().into_iter().map(|(id, n)| { let cur = if id == a.ws.id { "current" } else { "" }; Entry::new(&n, cur, move |a: &mut App| a.switch_to(&id)) }).collect();
            a.palette = Some(Palette::list("Switch workspace", e));
        }
        RenameWorkspace => a.ask_rename(a.ws.id.clone()),
        DeleteWorkspace => a.ask_delete(a.ws.id.clone()),
        Servers => a.show_servers(None),
        Vault => a.show_vault(),
        LockVault => a.lock_vault("Vault locked"),
        ConnectServer => {
            let mut e: Vec<Entry> = a.engine.hosts().into_iter().map(|h| {
                let id = MachineId(h.id.clone());
                let d = format!("{}@{}", h.effective_user(), h.host);
                Entry::new(h.title(), &d, move |a: &mut App| a.join(&id))
            }).collect();
            e.push(Entry::new("Add a server…", "", |a: &mut App| a.show_servers(Some(HostProfile::default()))));
            a.palette = Some(Palette::list("Connect to", e));
        }
        ImportSshConfig => {
            let home = crate::app::dirs_home();
            let known = a.engine.hosts();
            let new: Vec<HostProfile> = relay_core::ssh_config::import(&home.join(".ssh/config"), &home).into_iter().filter(|p| !known.iter().any(|h| h.id == p.id)).collect();
            let n = new.len();
            for p in new { if let Err(e) = a.engine.put_host(p) { a.error(e.to_string()); } }
            a.info(if n == 0 { "No new servers found in ~/.ssh/config".into() } else { format!("Imported {n} server(s)") });
        }
        Settings => a.show_settings(false),
        KeyBindings => a.show_settings(true),
        Theme => {
            a.reload_themes();
            let e = a.themes.iter().map(|t| { let n = t.name.clone(); Entry::new(&t.name, "", move |a: &mut App| { a.settings.theme = n; a.show_theme(None); a.save_settings(); }) }).collect();
            let at = a.themes.iter().position(|t| t.name == a.theme.name).unwrap_or(0);
            a.palette = Some(Palette::themes(e, at));
        }
        About => a.dialogs.push(Dialog::About),
    }
}

/// Whether a command can do anything now. Menus show the others greyed out.
pub fn possible(a: &App, c: Cmd) -> bool {
    use Cmd::*;
    let doc = a.doc();
    let pdf = a.tab().and_then(|t| t.viewer()).is_some_and(|v| v.is_pdf());
    let git = || doc.is_some_and(|d| d.git_base.is_some());
    match c {
        Find | FindNext | FindPrev | GotoLine if pdf => true,
        RevealInSidebar => a.location().is_some(),
        ToggleReadOnly => a.location().is_some_and(|l| !a.server_read_only(l)),
        Save | SaveAs | Undo | Redo | Indent | Unindent | ToggleComment | DuplicateLine | DeleteLine | JoinLines | MoveLineUp | MoveLineDown | UpperCase | LowerCase
        | SortLines | Autocomplete | FoldToggle | FoldAll | UnfoldAll | SelectAll | SelectWord | SelectAllOccurrences | SelectLine | SelectBrackets | SplitLines
        | AddCaretUp | AddCaretDown | Find | Replace | FindNext | FindPrev | GotoSymbol | GotoLine | MatchBracket | SetSyntax => doc.is_some(),
        RevertFile => doc.is_some_and(|d| d.d.dirty()),
        LocalHistory | Build | BuildSelect => doc.is_some_and(|d| d.d.location.is_some()),
        TogglePreview => doc.is_some_and(|d| crate::preview::supported(&d.d)),
        CloseTab | MoveToNextPane => a.tab().is_some(),
        NextTab | PrevTab => a.panes[a.pane].tabs.len() > 1,
        ClosePane | SplitClose | FocusNextPane | FocusPrevPane => a.panes.len() > 1,
        NextChange | PrevChange => doc.is_some_and(|d| !d.hunks.is_empty()),
        ResolveConflict => doc.is_some_and(|d| d.d.conflict.is_some()),
        BuildCancel => a.build.as_ref().is_some_and(|b| b.running),
        ToggleBuildOutput => a.build.is_some(),
        GitDiff | GitRevertFile => git(),
        GitStage | GitUnstage => doc.is_some() && repo(a).is_some(),
        GitCommit | GitPull | GitPush | GitCheckout | GitLog => repo(a).is_some(),
        LockVault => a.engine.vault.try_lock().is_ok_and(|v| v.unlocked()),
        _ => true,
    }
}

pub fn plain_options<'a>(t: &'a crate::theme::Theme, s: &'a relay_core::settings::Settings) -> editor::Options<'a> {
    editor::Options {
        theme: t, font: egui::FontId::monospace(s.font_size), line_height: (s.font_size * s.line_height.clamp(1.0, 3.0)).round(), line_numbers: s.line_numbers,
        minimap: s.minimap, highlight_line: s.highlight_line, whitespace: s.show_whitespace, pair: s.auto_pair, autocomplete: s.autocomplete,
        read_only: false, snippets: &s.snippets, syntax: "", headers: &[],
    }
}

/// Headers in the folder of a document, where one is just being included.
pub fn headers(a: &mut App, id: u64) -> Vec<String> {
    let Some(d) = a.docs.get(&id) else { return vec![] };
    let b = &d.d.buffer;
    if !relay_core::complete::is_c(&d.d.syntax) || d.d.missing || !b.line_text(b.line_of(b.main().head)).contains("include") { return vec![]; }
    let Some(dir) = d.d.location.as_ref().and_then(|l| l.parent()) else { return vec![] };
    match a.tree.dirs.get(&dir) {
        Some(Ok(e)) => e.iter().map(|e| &e.name).filter(|n| matches!(relay_core::path::extension(n), "h" | "hh" | "hpp" | "hxx" | "inc")).cloned().collect(),
        Some(Err(_)) => vec![],
        None => { a.refresh_dir(dir); vec![] }
    }
}

fn here(a: &App) -> Option<Location> { a.location().and_then(|l| l.parent()).or_else(|| a.ws.roots().next()) }

pub fn focus_editor(a: &mut App) { if let Some(t) = a.tab_mut() { t.view.want_focus = true; } }

/// Drops pending focus requests, so that they cannot win over a newer one.
pub fn unfocus_editor(a: &mut App) { for t in a.panes.iter_mut().flat_map(|p| &mut p.tabs) { t.view.want_focus = false; } }

/// Local shell plus every known server.
pub fn terminal_choices(a: &App, dir: Option<Location>) -> Vec<Entry> {
    let mut e = vec![Entry::new("Local", "", { let d = dir.clone(); move |a: &mut App| crate::terminal_view::open(a, MachineId::local(), d.filter(|d| d.machine.is_local()).map(|d| d.path)) })];
    for h in a.engine.hosts() {
        let id = MachineId(h.id.clone());
        let state = if a.engine.state(&id).online() { "connected" } else { "offline" };
        e.push(Entry::new(h.title(), state, move |a: &mut App| crate::terminal_view::open(a, id, None)));
    }
    e
}

fn repo(a: &App) -> Option<(MachineId, String)> {
    let l = a.location().cloned().or_else(|| a.ws.roots().next())?;
    a.repo(&l).map(|(l, _)| (l.machine.clone(), l.path.clone()))
}
fn git_run(a: &mut App, args: Vec<String>) {
    let Some((m, dir)) = repo(a) else { return a.note("Not in a Git repository") };
    git_at(a, Location::new(m, dir), args);
}
fn git_at(a: &mut App, l: Location, args: Vec<String>) {
    if a.deny_read_only(&l) { return; }
    // What the repository would run is shown once, and again if any of it is
    // new or has another content.
    let (mm, d) = (a.engine.machine(&l.machine), l.path.clone());
    a.task(async move { git::programs(&*mm, &d).await }, move |a, r| {
        let (root, programs) = match r { Ok(r) => r, Err(e) => return a.error(format!("Git: {e}")) };
        let place = Location::new(l.machine.clone(), root);
        let ids: Vec<String> = programs.iter().map(|p| p.id.clone()).collect();
        if programs.is_empty() || a.trusts("git", &place, &ids) { return git_now(a, l, args); }
        let most = 12;
        let new: Vec<&git::Program> = programs.iter().filter(|p| !a.trusts("git", &place, std::slice::from_ref(&p.id))).collect();
        let mut list = new.iter().take(most).map(|p| format!("•  {}", p.name.chars().take(100).collect::<String>())).collect::<Vec<_>>().join("\n");
        if new.len() > most { list.push_str(&format!("\n•  and {} more", new.len() - most)); }
        let what = if a.trusted_before("git", &place) { "Some of the programs that this repository brings are new, or not what they were when you agreed to them." } else { "This repository brings its own programs." };
        let text = format!("{}\n\n{what} “git {}” can run them with your rights:\n\n{list}\n\nThat is normal for a repository you have set up yourself. If you got the folder from someone else, look at them first.", a.describe(&place), args[0]);
        // They are looked at once more, as they may change while this is read.
        a.consent("Trust this repository?", text, "Trust and Continue", move |a| { a.trust("git", place, ids); git_at(a, l, args); });
    });
}
fn git_now(a: &mut App, l: Location, args: Vec<String>) {
    let (mm, dir) = (a.engine.machine(&l.machine), l.path.clone());
    a.note(format!("git {}…", args[0]));
    a.task(async move { let v: Vec<&str> = args.iter().map(String::as_str).collect(); git::run(&*mm, &dir, &v).await }, move |a, r| {
        match r { Ok(t) => { let t = t.trim().to_owned(); a.info(if t.is_empty() { "Done".into() } else { t }) } Err(e) => a.error(format!("Git: {e}")) }
        a.refresh_repo(l);
        for id in a.docs.keys().copied().collect::<Vec<_>>() { a.check(id, false); a.refresh_doc_git(id); }
    });
}
fn git_file(a: &mut App, args: &[&str]) {
    let Some(l) = a.doc().and_then(|d| d.d.location.clone()) else { return };
    let mut v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    v.push(l.path);
    git_run(a, v);
}
fn show_commit(a: &mut App, hash: String) {
    let Some((m, dir)) = repo(a).filter(|_| hash.len() >= 4 && hash.bytes().all(|b| b.is_ascii_hexdigit())) else { return };
    let mm = a.engine.machine(&m);
    a.task(async move { let r = git::read(&*mm, &dir, &["show", "--stat", "-p", &hash]).await; (hash, r) }, |a, (h, r)| match r {
        Ok(t) => {
            let mut d = relay_core::document::Document::untitled(1);
            d.title = format!("{h}.diff");
            d.syntax = "Diff".into();
            d.buffer = relay_core::buffer::Buffer::new(&t);
            let id = a.add_doc(d);
            a.show_doc(id);
        }
        Err(e) => a.error(e.to_string()),
    });
}
fn git_diff(a: &mut App) {
    let Some(d) = a.doc() else { return };
    let Some(base) = d.git_base.clone() else { return a.note("This file is not tracked by Git") };
    let (id, name) = (a.doc_id().unwrap(), d.d.title.clone());
    let t = a.new_tab(TabKind::Diff(Box::new(DiffTab::new(format!("{name} (last commit)"), base, id))));
    a.push_tab(t);
}

fn local_history(a: &mut App) {
    let Some((id, l, f)) = a.doc().and_then(|d| Some((a.doc_id()?, d.d.location.clone()?, d.d.format.clone()))) else { return a.note("Save the file first") };
    let name = l.name().to_owned();
    let e: Vec<Entry> = a.history.versions(&l).into_iter().map(|v| {
        let ago = v.time.elapsed().map(|d| age(d.as_secs())).unwrap_or_default();
        let (n, f, label) = (name.clone(), f.clone(), format!("{ago} — {}", v.label));
        let title = label.clone();
        Entry::new(&label, &format!("{} bytes", v.size), move |a: &mut App| {
            let t = std::fs::read(&v.path).ok().and_then(|b| text::decode(&b, Some(&f.encoding)).ok());
            match t {
                Some((t, _)) => { let t = a.new_tab(TabKind::Diff(Box::new(DiffTab::new(format!("{n} ({title})"), t, id)))); a.push_tab(t); }
                None => a.error("That version cannot be read any more"),
            }
        })
    }).collect();
    if e.is_empty() { return a.note(if a.history_of(&l).is_some() { "No history for this file yet" } else { "Relay keeps no local history of this file" }); }
    a.palette = Some(Palette::list("Local history", e));
}

fn age(s: u64) -> String {
    match s { 0..60 => "just now".into(), 60..3600 => format!("{} min ago", s / 60), 3600..86400 => format!("{} h ago", s / 3600), _ => format!("{} days ago", s / 86400) }
}
