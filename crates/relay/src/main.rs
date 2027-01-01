// No console window on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Dialogs and menus carry their continuation as a boxed closure.
#![allow(clippy::type_complexity)]

mod app;
mod commands;
mod detach;
mod dialogs;
mod drag;
mod editor;
mod find;
mod fonts;
mod icons;
mod instance;
mod keys;
mod latex;
mod merge_view;
mod motion;
mod pages;
mod palette;
mod rooms;
mod panes;
mod picture;
mod preview;
mod servers;
mod settings_ui;
mod sidebar;
mod terminal_view;
#[cfg(test)]
mod tests;
mod theme;
mod ui;
mod viewer;
mod web_view;

use relay_core::persist::Dirs;
use std::time::Instant;

const HELP: &str = "\
Relay — One editor. Every machine.

Usage: relay [PATH[:LINE] | ssh://[USER@]HOST[:PORT]/PATH]...

  relay .                          Add a folder to the workspace
  relay main.rs:42                 Open a file at a line
  relay ssh://devserver/srv/app    Open a file or folder on a server

Options:
  -w, --wait       Return when the given files are closed, e.g. for
                   git config --global core.editor \"relay --wait\"
  -h, --help       Show this help
  -V, --version    Show the version

Started from a terminal, Relay opens its window and returns. The window stays
when the terminal is closed.

RELAY_HOME       Keep all settings and state in this folder
RELAY_LOG        Log level, e.g. info or debug; Relay then stays in the terminal";

struct Window { app: app::App, started: Option<Instant> }

impl eframe::App for Window {
    fn logic(&mut self, _: &egui::Context, _: &mut eframe::Frame) {
        app::shortcuts(&mut self.app);
        self.app.logic();
    }
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        ui::show(&mut self.app, ui);
        for c in std::mem::take(&mut self.app.deferred) { commands::run(&mut self.app, c); }
        if let Some(t) = self.started.take() { log::info!("first frame after {} ms", t.elapsed().as_millis()); }
        if let Some(t) = ui.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Text(_) | egui::Event::Key { .. }))).then_some(self.app.frame_start) { log::debug!("input frame took {:.2} ms", t.elapsed().as_secs_f32() * 1000.0); }
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) { self.app.shutdown(); }
}

/// What is started from the Finder knows only the programs of the system.
/// Those of Homebrew and TeX come last, so they take nobody's place.
#[cfg(target_os = "macos")]
fn extend_path() {
    let mut p: Vec<_> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/Library/TeX/texbin"] { if !p.iter().any(|x| x == std::path::Path::new(d)) { p.push(d.into()); } }
    // SAFETY: no other thread runs yet.
    if let Ok(p) = std::env::join_paths(p) { unsafe { std::env::set_var("PATH", p); } }
}

/// Says why Relay cannot start where nobody would see it on a console.
#[cfg(windows)]
fn complain(text: &str) {
    #[link(name = "user32")]
    unsafe extern "system" { fn MessageBoxW(owner: *mut std::ffi::c_void, text: *const u16, title: *const u16, kind: u32) -> i32; }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    // SAFETY: both texts end with a zero; 0x10 shows them as an error.
    unsafe { MessageBoxW(std::ptr::null_mut(), wide(text).as_ptr(), wide("Relay").as_ptr(), 0x10); }
}

fn main() -> anyhow::Result<()> {
    let r = run();
    #[cfg(windows)]
    if let Err(e) = r.as_ref().map_err(|e| e.to_string()) {
        let more = if e.starts_with("cannot open a window") { "\n\nRelay needs a graphics driver with OpenGL 2.1 or newer." } else { "" };
        complain(&format!("Relay could not start: {e}{more}"));
    }
    r
}

fn run() -> anyhow::Result<()> {
    let started = Instant::now();
    // Relay starts itself for this; see `preview.rs`.
    if std::env::args_os().nth(1).is_some_and(|a| a == preview::ENGINE) {
        if std::env::args_os().nth(2).is_some_and(|a| a == "pdf") { relay_preview::pdf::serve(); } else { relay_preview::serve(); }
        return Ok(());
    }
    env_logger::Builder::from_env(env_logger::Env::new().filter_or("RELAY_LOG", "warn,relay=warn")).format_timestamp_millis().init();
    let mut open = Vec::new();
    let apart = std::env::args_os().nth(1).is_some_and(|a| a == detach::WINDOW);
    let mut wait = false;
    for a in std::env::args_os().skip(1 + apart as usize) {
        let a = a.to_string_lossy().into_owned();
        match a.as_str() {
            "-h" | "--help" => { println!("{HELP}"); return Ok(()); }
            "-V" | "--version" => { println!("relay {}", env!("CARGO_PKG_VERSION")); return Ok(()); }
            "-w" | "--wait" => wait = true,
            _ if a.starts_with("ssh://") => open.push(a),
            _ if a.starts_with('-') && !std::path::Path::new(&a).exists() => { eprintln!("relay: unknown option {a}\n\n{HELP}"); std::process::exit(2); }
            // The running instance may have another working directory.
            _ => open.push(std::path::absolute(&a).map(|p| p.to_string_lossy().into_owned()).unwrap_or(a)),
        }
    }
    let dirs = Dirs::discover();
    dirs.create()?;
    if instance::forward(&dirs, &open, wait) { return Ok(()); }
    if wait { return detach::wait(&dirs, &open); }
    #[cfg(unix)]
    if !apart && detach::in_terminal() { return detach::window(&open); }
    #[cfg(target_os = "macos")]
    extend_path();
    let [w, h] = app::window_size(&dirs);
    // On macOS, the one of the application itself is to stay. The taskbar of
    // Windows is often light, so the logo needs its dark tile there.
    let icon = match () {
        _ if cfg!(target_os = "macos") => egui::IconData::default(),
        _ if cfg!(windows) => eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/relay-256.png")).unwrap_or_else(|_| icons::window_icon()),
        _ => icons::window_icon(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("Relay").with_app_id("relay").with_icon(icon).with_inner_size([w, h]).with_min_inner_size([480.0, 320.0]).with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("Relay", options, Box::new(move |cc| {
        let mut app = app::App::new(cc.egui_ctx.clone(), dirs.clone(), open)?;
        let post = app.poster();
        let listening = instance::listen(&dirs, move |args, wait| post(Box::new(move |a| {
            let l: Vec<_> = args.iter().map(|x| a.open_arg(x)).collect();
            if let Some(w) = wait { a.wait_for(l, w); }
            a.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        })));
        if let Err(e) = listening { app.error(format!("Files opened from the command line will not reach this window: {e}")); }
        #[cfg(unix)]
        if apart { detach::ready(); }
        Ok(Box::new(Window { app, started: Some(started) }))
    })).map_err(|e| anyhow::anyhow!("cannot open a window: {e}"))
}
