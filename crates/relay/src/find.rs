//! Find and replace in the document, and search across machines.

use crate::app::{App, TabKind};
use egui::{Key, RichText, Sense, TextEdit, vec2};
use relay_core::buffer::{Edit, Sel};
use relay_core::search::{self, Hit, Query};
use relay_core::{Location, sync, text};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub struct FindBar {
    pub query: Query,
    pub with: String,
    pub replacing: bool,
    pub focus: bool,
    pub stale: bool,
    pub matches: Vec<Range<usize>>,
    error: Option<String>,
    /// What `matches` was computed for.
    key: Key3,
    /// A background search under way, for large documents.
    pending: Option<Key3>,
}

/// Document, version and query.
type Key3 = (u64, u64, Query);

/// Matches shown while searching. Replacing always covers all of them.
const MAX_MATCHES: usize = 100_000;
/// Larger documents are searched in the background while typing.
const INLINE_BYTES: usize = 4 << 20;

/// Character ranges of up to `max` non-empty matches.
fn find_all(q: &Query, t: &str, max: usize) -> Result<Vec<Range<usize>>, String> {
    if q.text.is_empty() { return Ok(vec![]); }
    let re = q.compile()?;
    let (mut byte, mut ch) = (0, 0);
    Ok(re.find_iter(t).filter(|m| !m.is_empty()).take(max).map(|m| {
        let start = ch + t[byte..m.start()].chars().count();
        ch = start + m.as_str().chars().count();
        byte = m.end();
        start..ch
    }).collect())
}

impl FindBar {
    fn set(&mut self, key: Key3, r: Result<Vec<Range<usize>>, String>) {
        (self.key, self.stale, self.pending) = (key, false, None);
        (self.matches, self.error) = match r { Ok(m) => (m, None), Err(e) => (vec![], Some(e)) };
    }

    pub fn update(&mut self, doc: u64, b: &relay_core::buffer::Buffer) {
        let key = (doc, b.version, self.query.clone());
        if !self.stale && self.key == key { return; }
        let r = find_all(&self.query, &b.text(), MAX_MATCHES);
        self.set(key, r);
    }

    /// Like `update`, but hands large documents back as a job for another thread.
    fn update_later(&mut self, doc: u64, b: &relay_core::buffer::Buffer) -> Option<(Key3, relay_core::buffer::Rope)> {
        if b.rope().len_bytes() <= INLINE_BYTES { self.update(doc, b); return None; }
        let key = (doc, b.version, self.query.clone());
        if (!self.stale && self.key == key) || self.pending.as_ref() == Some(&key) { return None; }
        self.matches.clear();
        self.error = None;
        self.stale = true;
        self.pending = Some(key.clone());
        Some((key, b.rope().clone()))
    }
}

pub fn step(a: &mut App, forward: bool) {
    let Some(id) = a.doc_id() else { return };
    let Some(mut f) = a.find.take() else { return crate::commands::run(a, crate::keys::Cmd::Find) };
    if let Some((d, v)) = a.both() {
        f.update(id, &d.d.buffer);
        let s = d.d.buffer.main();
        let i = if forward {
            f.matches.iter().position(|m| m.start >= s.end() && *m != s.range()).or((!f.matches.is_empty()).then_some(0))
        } else { f.matches.iter().rposition(|m| m.end <= s.start()).or(f.matches.len().checked_sub(1)) };
        if let Some(m) = i.map(|i| f.matches[i].clone()) { d.d.buffer.set_sels(vec![Sel::new(m.start, m.end)]); v.reveal = Some(true); }
    }
    a.find = Some(f);
}

fn toggles(ui: &mut egui::Ui, q: &mut Query) -> bool {
    let old = q.clone();
    for (v, l, tip) in [(&mut q.regex, ".*", "Regular expression"), (&mut q.case, "Aa", "Case sensitive"), (&mut q.word, "“ ”", "Whole word")] {
        ui.toggle_value(v, l).on_hover_text(tip);
    }
    old != *q
}

pub fn bar(a: &mut App, ui: &mut egui::Ui) {
    let Some(mut f) = a.find.take() else { return };
    let t = a.theme.clone();
    let mut close = ui.input(|i| i.key_pressed(Key::Escape)) && a.dialogs.is_empty() && a.palette.is_none();
    let (enter, shift) = ui.input(|i| (i.key_pressed(Key::Enter), i.modifiers.shift));
    let (mut next, mut one, mut all, mut select_all) = (None, false, false, false);
    ui.horizontal(|ui| {
        if toggles(ui, &mut f.query) { f.stale = true; }
        let w = (ui.available_width() - 330.0).max(120.0);
        let e = ui.add(TextEdit::singleline(&mut f.query.text).hint_text("Find").desired_width(w).font(egui::TextStyle::Monospace));
        if std::mem::take(&mut f.focus) { e.request_focus(); }
        if e.lost_focus() && enter { next = Some(!shift); e.request_focus(); }
        if ui.button("Find").clicked() { next = Some(true); }
        if ui.button("Prev").clicked() { next = Some(false); }
        if ui.button("Select All").clicked() { select_all = true; }
        let n = f.matches.len();
        ui.label(match &f.error { Some(e) => RichText::new(e).color(t.deleted), None if f.query.text.is_empty() => RichText::new(""), None if f.pending.is_some() => RichText::new("Searching…").color(t.muted), None => RichText::new(format!("{n}{} match{}", if n == MAX_MATCHES { "+" } else { "" }, if n == 1 { "" } else { "es" })).color(t.muted) });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| if crate::icons::button(ui, crate::icons::Icon::Close, t.muted, "Close").clicked() { close = true; });
    });
    if f.replacing {
        ui.horizontal(|ui| {
            ui.add_space(95.0);
            let w = (ui.available_width() - 330.0).max(120.0);
            let e = ui.add(TextEdit::singleline(&mut f.with).hint_text("Replace").desired_width(w).font(egui::TextStyle::Monospace));
            if e.lost_focus() && enter { one = true; e.request_focus(); }
            one |= ui.button("Replace").clicked();
            all = ui.button("Replace All").clicked();
        });
    }
    let mut job = None;
    let writable = a.doc().is_some_and(|d| d.merge.is_none() && !d.d.location.as_ref().is_some_and(|l| a.read_only(l)));
    if let Some(id) = a.doc_id() && let Some((d, v)) = a.both() {
        let b = &mut d.d.buffer;
        if select_all || one || all { f.update(id, b); } else { job = f.update_later(id, b); }
        if select_all && !f.matches.is_empty() { b.set_sels(f.matches.iter().map(|m| Sel::new(m.start, m.end)).collect()); v.want_focus = true; }
        if (one || all) && writable && let Ok(re) = f.query.compile() {
            let s = b.main().range();
            let t = b.text();
            // Unlike the matches on display, these are not limited in number.
            let ranges = find_all(&f.query, &t, usize::MAX).unwrap_or_default();
            let edits: Vec<Edit> = re.captures_iter(&t).filter(|c| !c[0].is_empty()).zip(ranges).filter(|(_, m)| all || *m == s)
                .map(|(c, range)| Edit { text: f.query.replacement(&c, &f.with), range }).collect();
            let n = edits.len();
            if n > 0 { b.edit_keeping_sels(edits); f.stale = true; f.update(id, b); }
            if all { a.note(format!("Replaced {n}")); }
        }
    }
    if let Some((key, rope)) = job {
        a.blocking(move || { let r = find_all(&key.2, &rope.to_string(), MAX_MATCHES); (key, r) }, |a, (key, r)| {
            if let Some(f) = &mut a.find && f.pending.as_ref() == Some(&key) { f.set(key, r); }
        });
    }
    a.find = Some(f);
    if let Some(d) = next.or(one.then_some(true)) { step(a, d); }
    if close { a.find = None; crate::commands::focus_editor(a); }
}

// ---- across files -------------------------------------------------------

#[derive(Default)]
pub struct SearchTab {
    pub query: Query,
    pub with: String,
    /// Limits the search to one location.
    pub scope: Option<Location>,
    hits: Vec<Hit>,
    files: usize,
    running: usize,
    stop: Arc<AtomicBool>,
    run: u64,
    /// What `hits` were found with. Replacing goes by this alone.
    found: Option<(Query, Option<Location>)>,
    message: String,
    fresh: bool,
}

const MAX_HITS: usize = 20_000;

impl SearchTab {
    pub fn focus(&mut self) { self.fresh = true; }
    /// Whether the results are complete and belong to what is typed now.
    fn replaceable(&self) -> bool { !self.hits.is_empty() && self.running == 0 && self.found.as_ref().is_some_and(|f| f.0 == self.query && f.1 == self.scope) }
}

fn tab_of(a: &mut App, tab: u64) -> Option<&mut SearchTab> {
    a.tab_by_id(tab).and_then(|t| if let TabKind::Search(s) = &mut t.kind { Some(&mut **s) } else { None })
}

fn start(a: &mut App, tab: u64) {
    let (ex, roots) = (a.settings.exclude.clone(), a.ws.roots().collect::<Vec<_>>());
    let Some(s) = tab_of(a, tab) else { return };
    s.stop.store(true, Ordering::Relaxed);
    s.stop = Arc::default();
    s.run += 1;
    s.hits.clear();
    (s.files, s.message, s.running, s.found) = (0, String::new(), 0, None);
    if s.query.text.is_empty() { return; }
    if let Err(e) = s.query.compile() { s.message = e; return; }
    let (q, stop, run) = (s.query.clone(), s.stop.clone(), s.run);
    s.found = Some((q.clone(), s.scope.clone()));
    let all: Vec<Location> = match &s.scope {
        Some(l) => vec![l.clone()],
        // A root inside another one would report everything twice.
        None => roots.iter().filter(|r| !roots.iter().any(|o| o != *r && r.is_within(o))).cloned().collect(),
    };
    let (up, down): (Vec<_>, Vec<_>) = all.into_iter().partition(|r| a.engine.state(&r.machine).online());
    let skipped: Vec<String> = down.iter().map(|l| a.engine.title(&l.machine)).collect();
    let n = up.len();
    if let Some(s) = tab_of(a, tab) {
        s.running = n;
        if n == 0 { s.message = "Add a folder to the workspace to search in it".into(); }
        if !skipped.is_empty() { s.message = format!("Not searched because offline: {}", skipped.join(", ")); }
    }
    let budget = search::Budget::new(MAX_HITS);
    for r in up {
        let post = a.poster();
        let (m, q, ex, stop2) = (a.engine.machine(&r.machine), q.clone(), ex.clone(), stop.clone());
        let title = a.engine.title(&r.machine);
        let f = search::grep(m, r.path, q, ex, stop2, budget.clone(), move |h| post(Box::new(move |a| if let Some(s) = tab_of(a, tab).filter(|s| s.run == run) {
            for h in h { if s.hits.last().is_none_or(|l| l.location != h.location) { s.files += 1; } s.hits.push(h); }
            if s.hits.len() >= MAX_HITS && !s.stop.swap(true, Ordering::Relaxed) { s.message = format!("Stopped after {MAX_HITS} results"); }
        })));
        a.task(f, move |a, r| if let Some(s) = tab_of(a, tab).filter(|s| s.run == run) { s.running -= 1; if let Err(e) = r { s.message = format!("{title}: {e}"); } });
    }
}

pub fn show(a: &mut App, ui: &mut egui::Ui, tab: u64, s: &mut SearchTab) {
    let t = a.theme.clone();
    ui.painter().rect_filled(ui.max_rect(), 0.0, t.editor);
    let enter = ui.input(|i| i.key_pressed(Key::Enter));
    let (mut go, mut replace, mut left) = (false, false, 95.0);
    egui::Frame::new().inner_margin(10.0).show(ui, |ui| {
        ui.horizontal(|ui| {
            toggles(ui, &mut s.query);
            left = ui.min_rect().width();
            let e = ui.add(TextEdit::singleline(&mut s.query.text).hint_text("Find in all folders of this workspace").desired_width((ui.available_width() - 100.0).max(100.0)).font(egui::TextStyle::Monospace));
            if std::mem::take(&mut s.fresh) { e.request_focus(); }
            go = (e.lost_focus() && enter) | ui.add(egui::Button::new("Find").min_size(vec2(82.0, 0.0))).clicked();
        });
        ui.horizontal(|ui| {
            ui.add_space(left);
            ui.add(TextEdit::singleline(&mut s.with).hint_text("Replace").desired_width((ui.available_width() - 100.0).max(100.0)).font(egui::TextStyle::Monospace));
            replace = ui.add_enabled(s.replaceable(), egui::Button::new("Replace All").min_size(vec2(82.0, 0.0))).on_disabled_hover_text("Search first. Only what is listed below is replaced.").clicked();
        });
        if let Some(l) = s.scope.clone() {
            ui.horizontal(|ui| { ui.label(RichText::new(format!("in {}", a.describe(&l))).color(t.muted)); if ui.small_button("Search everywhere").clicked() { s.scope = None; go = true; } });
        }
        let state = if s.running > 0 { "Searching… " } else { "" };
        let count = if s.hits.is_empty() && s.running == 0 { String::new() } else { format!("{} match{} in {} file{}", s.hits.len(), if s.hits.len() == 1 { "" } else { "es" }, s.files, if s.files == 1 { "" } else { "s" }) };
        ui.label(RichText::new(format!("{state}{count}  {}", s.message)).color(t.muted));
        // Rows: a header whenever the file changes, then its lines.
        let mut rows: Vec<(usize, bool)> = Vec::with_capacity(s.hits.len() + s.files);
        for i in 0..s.hits.len() {
            if i == 0 || s.hits[i].location != s.hits[i - 1].location { rows.push((i, true)); }
            rows.push((i, false));
        }
        let rh = (a.settings.font_size * 1.5).round();
        ui.spacing_mut().item_spacing.y = 0.0;
        let re = s.query.compile().ok();
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, rh, rows.len(), |ui, r| for (i, head) in &rows[r] {
            let h = &s.hits[*i];
            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), rh), Sense::click());
            if resp.hovered() { ui.painter().rect_filled(rect, 2.0, t.hover); ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand); }
            let p = ui.painter().with_clip_rect(rect);
            let font = egui::FontId::monospace(a.settings.font_size * 0.95);
            if *head {
                let path = match a.ws.root_of(&h.location) {
                    Some(r) if r.path != h.location.path => format!("{}/{}", r.name(), relay_core::path::relative(&h.location.path, &r.path)),
                    _ => h.location.path.clone(),
                };
                let at = p.text(rect.left_center(), egui::Align2::LEFT_CENTER, path, font.clone(), t.style("function"));
                p.text(at.right_center() + vec2(10.0, 0.0), egui::Align2::LEFT_CENTER, a.engine.title(&h.location.machine), font, t.accent);
            } else {
                p.text(rect.left_center() + vec2(48.0, 0.0), egui::Align2::RIGHT_CENTER, h.line + 1, font.clone(), t.faint);
                let mut job = egui::text::LayoutJob::default();
                let mut at = 0;
                let fmt = |bg| egui::TextFormat { font_id: font.clone(), color: t.text, background: bg, ..Default::default() };
                for m in re.iter().flat_map(|r| r.find_iter(&h.text)) { job.append(&h.text[at..m.start()], 0.0, fmt(egui::Color32::TRANSPARENT)); job.append(m.as_str(), 0.0, fmt(t.find)); at = m.end(); }
                job.append(&h.text[at..], 0.0, fmt(egui::Color32::TRANSPARENT));
                let g = p.layout_job(job);
                p.galley(egui::pos2(rect.min.x + 60.0, rect.center().y - g.size().y / 2.0), g, t.text);
            }
            if resp.clicked() { let (l, n) = (h.location.clone(), h.line); a.blocking(|| (), move |a, ()| a.open_at(l, Some(n))); }
        });
    });
    if go { a.blocking(|| (), move |a, ()| start(a, tab)); }
    if replace { ask_replace(a, tab, s); }
}

/// `text` with all matches replaced, or `None` if nothing changes.
fn replaced(q: &Query, re: &regex::Regex, text: &str, with: &str) -> Option<String> {
    // Empty matches are not shown among the results either.
    let new = re.replace_all(text, |c: &regex::Captures| if c[0].is_empty() { String::new() } else { q.replacement(c, with) });
    (new != text).then(|| new.into_owned())
}

fn ask_replace(a: &mut App, tab: u64, s: &SearchTab) {
    let Some((q, _)) = s.found.clone().filter(|_| s.replaceable()) else { return };
    let mut files: Vec<Location> = s.hits.iter().map(|h| h.location.clone()).collect();
    files.sort();
    files.dedup();
    let blocked = files.iter().filter(|l| a.read_only(l)).count();
    files.retain(|l| !a.read_only(l));
    if files.is_empty() { return a.info("All of these files are read-only."); }
    let mut text = format!("Replace “{}” with “{}” in {} file{}:\n\n", q.text, s.with, files.len(), if files.len() == 1 { "" } else { "s" });
    for l in files.iter().take(12) { text.push_str(&format!("•  {}\n", a.describe(l))); }
    if files.len() > 12 { text.push_str(&format!("•  and {} more\n", files.len() - 12)); }
    let kept = files.iter().filter(|l| a.history_of(l).is_some()).count();
    text.push_str(if kept == files.len() { "\nTheir previous versions are kept in local history." } else if kept == 0 { "\nTheir previous versions are not kept. This cannot be undone." } else { "\nThe previous versions of some of them are not kept. This cannot be undone everywhere." });
    if !s.message.is_empty() { text.push_str(&format!("\n\nThe search was not complete ({}). Files that are not listed stay as they are.", s.message)); }
    if blocked > 0 { text.push_str(&format!("\n\n{blocked} read-only file(s) will be skipped.")); }
    let (with, limit) = (s.with.clone(), a.settings.max_file_mb << 20);
    a.confirm("Replace in files?", text, "Replace", move |a| {
        let engine = a.engine.clone();
        // Files with unsaved edits are left to the user.
        let busy: Vec<Location> = a.docs.values().filter(|d| d.d.dirty() || d.d.saving).filter_map(|d| d.d.location.clone()).collect();
        let files: Vec<_> = files.into_iter().filter(|l| !a.read_only(l)).map(|l| (a.keep(&l, true), l)).collect();
        a.task(async move {
            let Ok(re) = q.compile() else { return (0, vec![]) };
            let (mut done, mut failed) = (0, Vec::new());
            for (keep, l) in files {
                if busy.contains(&l) { failed.push(format!("{}: has unsaved changes", l.name())); continue; }
                let m = engine.machine(&l.machine);
                let r = async {
                    let x = sync::load(&*m, &l.path, limit).await.map_err(|e| e.to_string())?;
                    let (t, f) = text::decode(&x.data, None).map_err(|e| e.to_string())?;
                    let Some(new) = replaced(&q, &re, &t, &with) else { return Ok(false) };
                    let bytes = text::encode(&new, &f).map_err(|e| e.to_string())?;
                    match sync::save(&*m, &l.path, sync::Expect::Version(x.base.hash, x.base.stat.size), &bytes, Some(&keep)).await.map_err(|e| e.to_string())? {
                        sync::Saved::Ok(_) => Ok(true),
                        _ => Err("changed at the same time".to_owned()),
                    }
                }.await;
                match r { Ok(true) => done += 1, Ok(false) => {} Err(e) => failed.push(format!("{}: {e}", l.name())) }
            }
            (done, failed)
        }, move |a, (done, failed)| {
            a.tell();
            a.info(format!("Replaced in {done} file(s)"));
            if !failed.is_empty() { a.error(format!("Not replaced: {}", failed.join("; "))); }
            for id in a.docs.keys().copied().collect::<Vec<_>>() { a.check(id, true); }
            start(a, tab);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_are_character_ranges() {
        let q = Query { text: "é.".into(), regex: true, ..Default::default() };
        assert_eq!(find_all(&q, "aéb éc é", 10).unwrap(), [1..3, 4..6]);
        assert_eq!(find_all(&q, "aéb éc é", 1).unwrap().len(), 1);
        assert!(find_all(&Query { text: "(".into(), regex: true, ..Default::default() }, "x", 1).is_err());
    }

    #[test]
    fn replacing_leaves_out_what_is_not_shown() {
        let q = |t: &str, regex| Query { text: t.into(), regex, ..Default::default() };
        let go = |q: Query, t, with| replaced(&q, &q.compile().unwrap(), t, with);
        assert_eq!(go(q("b*", true), "abba", "x").as_deref(), Some("axa"), "nothing is put between other characters");
        assert_eq!(go(q("x*", true), "abc", "-"), None);
        assert_eq!(go(q("a", false), "aba", "a"), None);
        assert_eq!(go(q("(a)(b)", true), "ab", "$2$1").as_deref(), Some("ba"));
    }
}
