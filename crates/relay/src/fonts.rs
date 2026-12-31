//! Editor font selection.

use crate::app::App;
use egui::{FontData, FontDefinitions, FontFamily};
use std::sync::Arc;

/// Applies the configured font; system lookup happens off the UI thread.
pub fn load(a: &mut App) {
    let want = a.settings.font.trim().to_owned();
    if want == a.font { return; }
    a.font = want.clone();
    if want.is_empty() { a.ctx.set_fonts(FontDefinitions::default()); return; }
    a.blocking(move || { let f = find(&want); (want, f) }, |a, (want, f)| {
        if a.font != want { return; }
        let Some((data, index)) = f else { return a.error(format!("Font “{want}” was not found")) };
        let mut d = FontDefinitions::default();
        d.font_data.insert("user".into(), Arc::new(FontData { index, ..FontData::from_owned(data) }));
        d.families.entry(FontFamily::Monospace).or_default().insert(0, "user".into());
        a.ctx.set_fonts(d);
    });
}

fn find(name: &str) -> Option<(Vec<u8>, u32)> {
    if name.contains(['/', '\\']) { return Some((std::fs::read(name).ok()?, 0)); }
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let id = db.query(&fontdb::Query { families: &[fontdb::Family::Name(name)], ..Default::default() })?;
    db.with_face_data(id, |d, i| (d.to_vec(), i))
}

pub fn monospace_families() -> Vec<String> {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let mut v: Vec<String> = db.faces().filter(|f| f.monospaced).filter_map(|f| Some(f.families.first()?.0.clone())).collect();
    v.sort();
    v.dedup();
    v
}
