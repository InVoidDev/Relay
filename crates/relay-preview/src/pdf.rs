//! Draws the pages of a PDF document, on a thread of its own.

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::{BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, TransformExt, interpret_page};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::vello_cpu::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, mpsc};

/// Larger requests are drawn smaller, to bound memory.
const MAX_PIXELS: f32 = 24e6;
const MAX_SIDE: f32 = 8000.0;

/// Fonts and pictures are kept for this many pages, not for a whole book.
const CACHED_PAGES: usize = 48;

type Data = Arc<Vec<u8>>;
enum Msg { Load(u64, Data, String), Want(Vec<(usize, f32)>), Text(Vec<usize>), Unlock(String) }

/// A character and its box on the page: left, top, right and bottom in points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Letter { pub c: char, pub at: [f32; 4] }

pub enum PdfEvent {
    /// Page sizes in points, for the document loaded as `version`.
    Loaded { version: u64, pages: Vec<(f32, f32)> },
    /// `scale` is the one asked for, in pixels per point.
    Page { version: u64, page: usize, scale: f32, width: u32, height: u32, rgba: Vec<u8> },
    /// The characters of a page in the order they are drawn, with blanks and line ends added.
    Text { version: u64, page: usize, letters: Vec<Letter> },
    /// `locked` means that a password may help.
    Failed { version: u64, error: String, locked: bool },
}

/// A document being shown. Dropping it ends its thread.
pub struct Pages { tx: mpsc::Sender<Msg> }

impl Pages {
    pub fn new(emit: impl Fn(PdfEvent) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("pdf".into()).stack_size(16 << 20).spawn(move || run(rx, emit)).expect("cannot start a thread");
        Self { tx }
    }
    pub fn load(&self, version: u64, data: Arc<Vec<u8>>, password: &str) { let _ = self.tx.send(Msg::Load(version, data, password.into())); }
    /// Tries a password on the document that was refused as locked.
    pub fn unlock(&self, password: &str) { let _ = self.tx.send(Msg::Unlock(password.into())); }
    /// Asks for the text of pages. Drawing goes first.
    pub fn text(&self, pages: Vec<usize>) { let _ = self.tx.send(Msg::Text(pages)); }
    /// Asks for pages, most urgent first. Replaces requests not yet drawn.
    pub fn want(&self, pages: Vec<(usize, f32)>) { let _ = self.tx.send(Msg::Want(pages)); }
}

fn run(rx: mpsc::Receiver<Msg>, emit: impl Fn(PdfEvent)) {
    let mut now = None;
    loop {
        // A damaged document must not take the preview down.
        let version = now.as_ref().map_or(0, |n: &(u64, Pdf)| n.0);
        match catch_unwind(AssertUnwindSafe(|| serve(now.take(), &rx, &emit))) {
            Ok(Some(n)) => now = Some(n),
            Ok(None) => return,
            Err(_) => emit(PdfEvent::Failed { version, error: "This document could not be displayed.".into(), locked: false }),
        }
    }
}

/// Reads a document. The flag tells whether a password may help.
fn open(data: Data, password: &str) -> Result<Pdf, (&'static str, bool)> {
    match catch_unwind(AssertUnwindSafe(|| Pdf::new_with_password(data, password))).unwrap_or(Err(LoadPdfError::Invalid)) {
        Ok(p) if p.pages().is_empty() => Err(("This document has no pages.", false)),
        Ok(p) => Ok(p),
        Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => Err((if password.is_empty() { "This document is protected by a password." } else { "That password is not correct." }, true)),
        Err(LoadPdfError::Decryption(_)) => Err(("This document is encrypted in a way that is not supported.", false)),
        Err(LoadPdfError::Invalid) => Err(("This is not a readable PDF document.", false)),
    }
}

/// Draws one document until the next can be opened, which is returned. One
/// that cannot, perhaps because it is still being written, changes nothing.
fn serve(now: Option<(u64, Pdf)>, rx: &mpsc::Receiver<Msg>, emit: &impl Fn(PdfEvent)) -> Option<(u64, Pdf)> {
    let version = now.as_ref().map_or(0, |n| n.0);
    let pages: &[Page<'_>] = now.as_ref().map_or(&[], |n| n.1.pages());
    if now.is_some() { emit(PdfEvent::Loaded { version, pages: pages.iter().map(|p| p.render_dimensions()).collect() }); }
    let mut locked: Option<(u64, Data)> = None;
    let (mut queue, mut texts): (Vec<(usize, f32)>, Vec<usize>) = Default::default();
    let (mut cache, mut used) = (RenderCache::new(), 0);
    let set = InterpreterSettings::default();
    loop {
        let m = if queue.is_empty() && texts.is_empty() { Some(rx.recv().ok()?) } else { match rx.try_recv() { Ok(m) => Some(m), Err(mpsc::TryRecvError::Empty) => None, Err(_) => return None } };
        match m {
            Some(m @ (Msg::Load(..) | Msg::Unlock(_))) => {
                let (v, d, p) = match (m, &locked) { (Msg::Load(v, d, p), _) => (v, d, p), (Msg::Unlock(p), Some((v, d))) => (*v, d.clone(), p), _ => continue };
                match open(d.clone(), &p) {
                    Ok(pdf) => return Some((v, pdf)),
                    Err((error, l)) => { locked = l.then_some((v, d)); emit(PdfEvent::Failed { version: v, error: error.into(), locked: l }); }
                }
                continue;
            }
            Some(Msg::Want(q)) => { queue = q; continue; }
            Some(Msg::Text(q)) => { texts = q; continue; }
            None => {}
        }
        if queue.is_empty() {
            let page = texts.remove(0);
            // Without its text a page can still be read.
            if let Some(p) = pages.get(page) { emit(PdfEvent::Text { version, page, letters: catch_unwind(AssertUnwindSafe(|| letters(p, &set))).unwrap_or_default() }); }
            continue;
        }
        let (page, scale) = queue.remove(0);
        let Some(p) = pages.get(page) else { continue };
        used += 1;
        if used % CACHED_PAGES == 0 { cache = RenderCache::new(); }
        let (w, h) = p.render_dimensions();
        let k = scale.min((MAX_PIXELS / (w * h)).sqrt()).min(MAX_SIDE / w.max(h)).max(0.01);
        let s = PixmapSettings { x_scale: k, y_scale: k, bg_color: WHITE };
        // Hinting distorts text that is meant to look like print.
        let look = RenderSettings { hinting: false, ..Default::default() };
        let Ok(img) = catch_unwind(AssertUnwindSafe(|| render(p, &cache, &set, &look, &s))) else {
            // One broken page stays blank; the others are fine.
            cache = RenderCache::new();
            emit(PdfEvent::Page { version, page, scale, width: 1, height: 1, rgba: vec![255; 4] });
            continue;
        };
        emit(PdfEvent::Page { version, page, scale, width: img.width() as u32, height: img.height() as u32, rgba: img.data_as_u8_slice().to_vec() });
    }
}

/// The characters of a page, found by drawing it without drawing anything.
fn letters(p: &Page<'_>, set: &InterpreterSettings) -> Vec<Letter> {
    let (w, h) = p.render_dimensions();
    let cache = InterpreterCache::new();
    let mut c = Context::new(p.initial_transform(true).to_kurbo(), Rect::new(0.0, 0.0, w as f64, h as f64), &cache, p.xref(), set.clone());
    let mut t = Reader::default();
    interpret_page(p, &mut c, &mut t);
    t.out
}

#[derive(Default)]
struct Reader { out: Vec<Letter>, last: Option<(Rect, f64)> }

impl Reader {
    fn glyph(&mut self, g: &Glyph<'_>, place: Affine) {
        let text = match g.as_unicode() { Some(BfString::Char(c)) => c.to_string(), Some(BfString::String(s)) => s, None => return };
        let wide = match g { Glyph::Outline(o) => o.advance_width().unwrap_or(500.0), Glyph::Type3(t) => t.advance_width().unwrap_or(500.0) } as f64;
        let r = place.transform_rect_bbox(Rect::new(0.0, -200.0, wide, 800.0));
        let size = r.height();
        if !(r.x0.is_finite() && r.y0.is_finite() && size > 0.0 && size.is_finite()) { return; }
        if let Some((l, s)) = self.last {
            let edge = |c| Letter { c, at: [l.x1 as f32, l.y0 as f32, l.x1 as f32, l.y1 as f32] };
            let same_line = (l.y1 - r.y1).abs() < 0.5 * s.max(size) && r.x0 > l.x0 - 0.5 * s;
            if !same_line { self.out.push(edge('\n')); }
            else if r.x0 - l.x1 > 0.15 * s && !text.starts_with(' ') && self.out.last().is_none_or(|x| x.c != ' ') { self.out.push(edge(' ')); }
        }
        // Ligatures are one glyph for several characters.
        let n = text.chars().count().max(1) as f64;
        for (i, c) in text.chars().filter(|c| !c.is_control()).enumerate() {
            let at = |k: usize| (r.x0 + r.width() * k as f64 / n) as f32;
            self.out.push(Letter { c: if c == '\u{a0}' { ' ' } else { c }, at: [at(i), r.y0 as f32, at(i + 1), r.y1 as f32] });
        }
        self.last = Some((r, size));
    }
}

impl<'a> Device<'a> for Reader {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) { for g in run.glyphs() { self.glyph(g, props.transform * g.transform()); } }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_rect(&mut self, _: &Rect, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_clip_rect(&mut self, _: &Rect) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode, _: bool, _: bool) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Two pages; the first has a red square of 50 points in its lower left corner.
    fn sample() -> Vec<u8> {
        let objects = ["<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2>>", "<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 5 0 R>>",
            "<</Type/Page/Parent 2 0 R/MediaBox[0 0 100 300]>>", "<</Length 24>>stream\n1 0 0 rg 0 0 50 50 re f \nendstream"];
        let (mut out, mut at) = (b"%PDF-1.4\n".to_vec(), Vec::new());
        for (i, o) in objects.iter().enumerate() { at.push(out.len()); out.extend(format!("{} 0 obj{o}endobj\n", i + 1).bytes()); }
        let x = out.len();
        out.extend(format!("xref\n0 6\n0000000000 65535 f \n{}trailer<</Size 6/Root 1 0 R>>\nstartxref\n{x}\n%%EOF", at.iter().map(|a| format!("{a:010} 00000 n \n")).collect::<String>()).bytes());
        out
    }

    #[test]
    fn pages_are_drawn_at_the_requested_size() {
        let (tx, rx) = mpsc::channel();
        let p = Pages::new(move |e| { let _ = tx.send(e); });
        let next = || rx.recv_timeout(Duration::from_secs(20)).expect("no answer");
        p.load(1, Arc::new(b"nonsense".to_vec()), "");
        assert!(matches!(next(), PdfEvent::Failed { version: 1, .. }));
        p.load(2, Arc::new(sample()), "");
        let PdfEvent::Loaded { version: 2, pages } = next() else { panic!() };
        assert_eq!(pages, [(200.0, 100.0), (100.0, 300.0)]);
        p.want(vec![(0, 2.0), (7, 1.0), (1, 1.0)]);
        let PdfEvent::Page { page: 0, width: 400, height: 200, rgba, .. } = next() else { panic!() };
        let at = |x: usize, y: usize| rgba[(y * 400 + x) * 4..][..4].to_vec();
        assert_eq!((at(50, 150), at(50, 50), at(150, 150)), (vec![255, 0, 0, 255], vec![255; 4], vec![255; 4]));
        assert!(matches!(next(), PdfEvent::Page { page: 1, width: 100, height: 300, .. }));
        // Absurd sizes are bounded.
        p.want(vec![(0, 1000.0)]);
        let PdfEvent::Page { width, height, scale, .. } = next() else { panic!() };
        assert!(width as f32 * height as f32 <= MAX_PIXELS && scale == 1000.0);
    }

    fn text(v: &[Letter]) -> String { v.iter().map(|l| l.c).collect() }

    #[test]
    fn protected_documents_open_with_their_password() {
        let (tx, rx) = mpsc::channel();
        let p = Pages::new(move |e| { let _ = tx.send(e); });
        let next = || rx.recv_timeout(Duration::from_secs(20)).expect("no answer");
        p.load(1, Arc::new(include_bytes!("../testdata/locked.pdf").to_vec()), "");
        assert!(matches!(next(), PdfEvent::Failed { version: 1, locked: true, error } if error.contains("protected")));
        p.unlock("wrong");
        assert!(matches!(next(), PdfEvent::Failed { version: 1, locked: true, error } if error.contains("not correct")));
        p.unlock("open-me");
        assert!(matches!(next(), PdfEvent::Loaded { version: 1, .. }));
        p.text(vec![0]);
        let PdfEvent::Text { page: 0, letters, .. } = next() else { panic!() };
        assert_eq!(text(&letters), "A secret page");
        // Characters lie where they are drawn: at 20 from the left, 70 from the bottom.
        let (a, e) = (letters[0].at, letters[letters.len() - 1].at);
        assert!((a[0] - 20.0).abs() < 1.0 && a[1] < 25.0 && a[3] > 30.0 && a[3] < 36.0 && (80.0..120.0).contains(&e[2]), "{a:?} {e:?}");
        // A damaged newer version leaves the open one in place.
        p.load(2, Arc::new(b"%PDF-1.7 half written".to_vec()), "");
        assert!(matches!(next(), PdfEvent::Failed { version: 2, locked: false, .. }));
        p.want(vec![(0, 1.0)]);
        assert!(matches!(next(), PdfEvent::Page { version: 1, page: 0, width: 200, .. }));
    }
}
