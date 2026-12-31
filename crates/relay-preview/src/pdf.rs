//! Draws the pages of a PDF document, in a process of its own.
//!
//! A document can ask for more memory, stack or time than there is, and what
//! goes wrong then cannot be caught. So the process gets one task at a time and
//! has to finish it within a limit. A page that ends it is left blank, and the
//! others are drawn by the next process.

use crate::Place;
use crate::helper::{Engine, bytes, floats, limit, number, read, write};
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::{BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings, SoftMask, TransformExt, interpret_page};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::vello_cpu::kurbo::{Affine, BezPath, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::collections::HashSet;
use std::io::{BufReader, BufWriter};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::process::ChildStdin;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Larger requests are drawn smaller, to bound memory.
const MAX_PIXELS: f32 = 24e6;
const MAX_SIDE: f32 = 8000.0;

/// Fonts and pictures are kept for this many pages, not for a whole book.
const CACHED_PAGES: usize = 48;

type Data = Arc<Vec<u8>>;
enum Msg { Load(u64, Data, String), Want(Vec<(usize, f32)>), Text(Vec<usize>), Unlock(String) }

/// The longest a page may take, or opening the document.
const PATIENCE: Duration = Duration::from_secs(30);
/// Without anything to do for this long, the process ends until it is needed.
const REST: Duration = Duration::from_secs(120);
/// Pages of a document that may fail before it is given up.
const MAX_BAD: usize = 8;
/// Limits for what the process answers.
const MAX_PAGES: usize = 200_000;
const MAX_LETTERS: usize = 2_000_000;
const MAX_ANSWER: usize = MAX_PIXELS as usize * 4 + (1 << 20);
const _: () = assert!(MAX_LETTERS * 20 < MAX_ANSWER && MAX_PAGES * 8 < MAX_ANSWER);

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

/// A document being shown. Dropping it ends its process.
pub struct Pages { tx: mpsc::Sender<In> }
enum In { Do(Msg), /** From the process with this number: an answer, or that it has ended. */ Out(u64, Option<PdfEvent>), Close }
impl Drop for Pages { fn drop(&mut self) { let _ = self.tx.send(In::Close); } }

impl Pages {
    pub fn new(place: Place, emit: impl Fn(PdfEvent) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let t = std::thread::Builder::new().name("pdf".into());
        match place {
            Place::Thread => {
                let (inner, irx) = mpsc::channel();
                // Passes on until this is dropped.
                std::thread::spawn(move || while let Ok(In::Do(m)) = rx.recv() { if inner.send(m).is_err() { break; } });
                t.stack_size(16 << 20).spawn(move || run(irx, emit))
            }
            Place::Process(program, args) => { let back = tx.clone(); t.spawn(move || Host { program, args, back, count: 0, now: None, shown: None, next: None, locked: None, pages: 0, queue: vec![], texts: vec![], bad: HashSet::new(), busy: None, emit: Box::new(emit) }.run(rx)) }
        }.expect("cannot start a thread");
        Self { tx }
    }
    pub fn load(&self, version: u64, data: Arc<Vec<u8>>, password: &str) { let _ = self.tx.send(In::Do(Msg::Load(version, data, password.into()))); }
    /// Tries a password on the document that was refused as locked.
    pub fn unlock(&self, password: &str) { let _ = self.tx.send(In::Do(Msg::Unlock(password.into()))); }
    /// Asks for the text of pages. Drawing goes first.
    pub fn text(&self, pages: Vec<usize>) { let _ = self.tx.send(In::Do(Msg::Text(pages))); }
    /// Asks for pages, most urgent first. Replaces requests not yet drawn.
    pub fn want(&self, pages: Vec<(usize, f32)>) { let _ = self.tx.send(In::Do(Msg::Want(pages))); }
}

// ---- the application's side ---------------------------------------------

type Loading = (u64, Data, String);
/// What the process works on.
enum Task { /** The document; whether it was shown before. */ Open(Loading, bool), Page(usize, f32), Text(usize) }

struct Host {
    program: PathBuf,
    args: Vec<String>,
    back: mpsc::Sender<In>,
    count: u64,
    /// The process, which has `shown` open unless it is opening something.
    now: Option<(u64, Engine, BufWriter<ChildStdin>)>,
    shown: Option<Loading>,
    next: Option<Loading>,
    locked: Option<(u64, Data)>,
    /// How many `shown` has.
    pages: usize,
    queue: Vec<(usize, f32)>,
    texts: Vec<usize>,
    /// Pages that ended a process.
    bad: HashSet<usize>,
    busy: Option<(Task, Instant)>,
    emit: Box<dyn Fn(PdfEvent) + Send>,
}

fn blank(version: u64, page: usize, scale: f32) -> PdfEvent { PdfEvent::Page { version, page, scale, width: 1, height: 1, rgba: vec![255; 4] } }

impl Host {
    fn run(mut self, rx: mpsc::Receiver<In>) {
        loop {
            while self.busy.is_none() && let Some(t) = self.pick() { self.start(t); }
            let m = rx.recv_timeout(if self.busy.is_some() { Duration::from_millis(100) } else if self.now.is_some() { REST } else { Duration::from_secs(3600) });
            match m {
                Ok(In::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Ok(In::Do(Msg::Load(v, d, p))) => self.next = Some((v, d, p)),
                Ok(In::Do(Msg::Unlock(p))) => if let Some((v, d)) = &self.locked { self.next = Some((*v, d.clone(), p)); },
                Ok(In::Do(Msg::Want(q))) => self.queue = q,
                Ok(In::Do(Msg::Text(q))) => self.texts = q,
                Ok(In::Out(n, e)) => if self.now.as_ref().is_some_and(|x| x.0 == n) { match e { Some(e) => self.answered(e), None => self.failed("This document is too complex to be displayed.") } },
                Err(mpsc::RecvTimeoutError::Timeout) => if self.busy.is_none() { self.now = None; },
            }
            if self.busy.as_ref().is_some_and(|b| b.1.elapsed() > PATIENCE) { self.failed("Displaying this document took too long."); }
            if self.busy.is_some() && self.now.as_ref().is_some_and(|n| n.1.swollen()) { self.failed("This document is too complex to be displayed."); }
        }
    }

    fn pick(&mut self) -> Option<Task> {
        if let Some(l) = self.next.take() { return Some(Task::Open(l, false)); }
        let version = self.shown.as_ref()?.0;
        while let Some(&(page, scale)) = self.queue.first() {
            if page < self.pages && !self.bad.contains(&page) { break; }
            self.queue.remove(0);
            if page < self.pages { (self.emit)(blank(version, page, scale)); }
        }
        while let Some(&page) = self.texts.first() {
            if page < self.pages && !self.bad.contains(&page) { break; }
            self.texts.remove(0);
            if page < self.pages { (self.emit)(PdfEvent::Text { version, page, letters: vec![] }); }
        }
        if self.queue.is_empty() && self.texts.is_empty() { return None; }
        if self.now.is_none() { return Some(Task::Open(self.shown.clone()?, true)); }
        Some(if self.queue.is_empty() { Task::Text(self.texts.remove(0)) } else { let (p, s) = self.queue.remove(0); Task::Page(p, s) })
    }

    fn start(&mut self, t: Task) {
        self.busy = Some((t, Instant::now()));
        if self.now.is_none() {
            self.count += 1;
            match self.process(self.count) {
                Ok(p) => self.now = Some(p),
                Err(e) => { log::warn!("cannot start the PDF engine: {e}"); return self.failed("The document could not be displayed."); }
            }
        }
        let (Some((_, _, w)), Some((t, _))) = (&mut self.now, &self.busy) else { return };
        // A failure to write shows as the end of the process.
        let _ = match t {
            Task::Open((v, d, p), _) => write(w, b'l', &[&v.to_le_bytes(), &(p.len() as u64).to_le_bytes(), p.as_bytes(), d]),
            Task::Page(p, s) => write(w, b'p', &[&(*p as u64).to_le_bytes(), &s.to_le_bytes()]),
            Task::Text(p) => write(w, b't', &[&(*p as u64).to_le_bytes()]),
        };
    }

    fn process(&self, n: u64) -> std::io::Result<(u64, Engine, BufWriter<ChildStdin>)> {
        let (e, i, o) = Engine::start(&self.program, &self.args)?;
        let back = self.back.clone();
        std::thread::Builder::new().name("pdf reader".into()).spawn(move || {
            let mut o = BufReader::new(o);
            while let Some(e) = read(&mut o, MAX_ANSWER).and_then(|(tag, b)| received(tag, &b)) { if back.send(In::Out(n, Some(e))).is_err() { return; } }
            let _ = back.send(In::Out(n, None));
        })?;
        Ok((n, e, BufWriter::new(i)))
    }

    /// Takes an answer, if it is one to the task.
    fn answered(&mut self, e: PdfEvent) {
        let Some((t, _)) = self.busy.take() else { return self.now = None };
        let shown = self.shown.as_ref().map_or(0, |s| s.0);
        match (t, e) {
            (Task::Open(l, again), PdfEvent::Loaded { version, pages }) if version == l.0 && (!again || pages.len() == self.pages) => {
                if again { return; }
                self.pages = pages.len();
                (self.shown, self.locked) = (Some(l), None);
                (self.queue, self.texts, self.bad) = Default::default();
                (self.emit)(PdfEvent::Loaded { version, pages });
            }
            // The one before stays open.
            (Task::Open(l, false), PdfEvent::Failed { version, error, locked }) if version == l.0 => {
                self.locked = locked.then_some((version, l.1));
                (self.emit)(PdfEvent::Failed { version, error, locked });
            }
            (Task::Page(p, s), PdfEvent::Page { version, page, scale, width, height, rgba }) if (version, page, scale) == (shown, p, s) => (self.emit)(PdfEvent::Page { version, page, scale, width, height, rgba }),
            (Task::Text(p), PdfEvent::Text { version, page, letters }) if (version, page) == (shown, p) => (self.emit)(PdfEvent::Text { version, page, letters }),
            (t, _) => { self.busy = Some((t, Instant::now())); self.failed("This document could not be displayed."); }
        }
    }

    /// Ends the process, which has not managed what it was given.
    fn failed(&mut self, why: &str) {
        self.now = None;
        let Some((t, _)) = self.busy.take() else { return };
        let shown = self.shown.as_ref().map_or(0, |s| s.0);
        let give_up = |s: &mut Self, version| { (s.shown, s.queue, s.texts) = Default::default(); (s.emit)(PdfEvent::Failed { version, error: why.into(), locked: false }); };
        match t {
            Task::Open(l, true) => give_up(self, l.0),
            Task::Open(l, false) => (self.emit)(PdfEvent::Failed { version: l.0, error: why.into(), locked: false }),
            Task::Page(page, scale) => { self.bad.insert(page); (self.emit)(blank(shown, page, scale)); }
            Task::Text(page) => { self.bad.insert(page); (self.emit)(PdfEvent::Text { version: shown, page, letters: vec![] }); }
        }
        if self.bad.len() > MAX_BAD { give_up(self, shown); }
    }
}

/// Reads an answer, which may be anything.
fn received(tag: u8, b: &[u8]) -> Option<PdfEvent> {
    let (version, b) = number(b)?;
    Some(match tag {
        b'L' => {
            let pages: Vec<(f32, f32)> = b.as_chunks::<8>().0.iter().map(|c| floats::<2>(c).map(|([w, h], _)| (w, h))).collect::<Option<_>>()?;
            if pages.is_empty() || pages.len() > MAX_PAGES || pages.iter().any(|p| !(p.0.is_finite() && p.1.is_finite() && p.0 > 0.0 && p.1 > 0.0)) { return None; }
            PdfEvent::Loaded { version, pages }
        }
        b'P' => {
            let (page, b) = number(b)?;
            let ([scale], b) = floats(b)?;
            let (size, rgba) = number(b)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            if width as f32 > MAX_SIDE + 1.0 || height as f32 > MAX_SIDE + 1.0 || rgba.len() as u64 != width as u64 * height as u64 * 4 { return None; }
            PdfEvent::Page { version, page: page as usize, scale, width, height, rgba: rgba.to_vec() }
        }
        b'T' => {
            let (page, b) = number(b)?;
            let letters = b.as_chunks::<20>().0.iter().map(|x| Some(Letter { c: char::from_u32(u32::from_le_bytes(x[..4].try_into().ok()?))?, at: floats(&x[4..])?.0 })).collect::<Option<Vec<_>>>()?;
            if letters.len() > MAX_LETTERS { return None; }
            PdfEvent::Text { version, page: page as usize, letters }
        }
        b'E' => PdfEvent::Failed { version, locked: *b.first()? == 1, error: String::from_utf8_lossy(&b[1..]).chars().take(300).collect() },
        _ => return None,
    })
}

// ---- the engine's side --------------------------------------------------

/// The process. Returns when the other side is gone.
pub fn serve() {
    limit();
    let out = Mutex::new(BufWriter::new(std::io::stdout()));
    let emit = move |e| {
        let o = &mut *out.lock().unwrap();
        let n = |n: u64| n.to_le_bytes();
        let _ = match e {
            PdfEvent::Loaded { version, pages } => write(o, b'L', &[&n(version), &pages.iter().take(MAX_PAGES + 1).flat_map(|p| bytes(&[p.0, p.1])).collect::<Vec<u8>>()]),
            PdfEvent::Page { version, page, scale, width, height, rgba } => write(o, b'P', &[&n(version), &n(page as u64), &bytes(&[scale]), &n((width as u64) << 32 | height as u64), &rgba]),
            PdfEvent::Text { version, page, letters } => write(o, b'T', &[&n(version), &n(page as u64), &letters.iter().take(MAX_LETTERS).flat_map(|l| { let mut b = (l.c as u32).to_le_bytes().to_vec(); b.extend(bytes(&l.at)); b }).collect::<Vec<u8>>()]),
            PdfEvent::Failed { version, error, locked } => write(o, b'E', &[&n(version), &[locked as u8], error.as_bytes()]),
        };
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new().name("engine".into()).stack_size(16 << 20).spawn(move || run(rx, emit)).expect("cannot start a thread");
    let mut input = BufReader::new(std::io::stdin());
    // The other side is trusted, and documents may be large.
    while let Some((tag, mut b)) = read(&mut input, u32::MAX as usize) {
        let m = (|| Some(match tag {
            b'l' => {
                let (v, rest) = number(&b)?;
                let (n, rest) = number(rest)?;
                let (p, _) = rest.split_at_checked(n as usize)?;
                let p = String::from_utf8_lossy(p).into_owned();
                // In place, as it may be large.
                b.drain(..16 + n as usize);
                Msg::Load(v, Arc::new(std::mem::take(&mut b)), p)
            }
            b'p' => { let (p, b) = number(&b)?; Msg::Want(vec![(p as usize, floats::<1>(b)?.0[0])]) }
            b't' => Msg::Text(vec![number(&b)?.0 as usize]),
            _ => return None,
        }))();
        let Some(m) = m else { return };
        if tx.send(m).is_err() { return; }
    }
}

fn run(rx: mpsc::Receiver<Msg>, emit: impl Fn(PdfEvent)) {
    let mut now = None;
    loop {
        // A damaged document must not take the preview down.
        let version = now.as_ref().map_or(0, |n: &(u64, Pdf)| n.0);
        match catch_unwind(AssertUnwindSafe(|| show(now.take(), &rx, &emit))) {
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
fn show(now: Option<(u64, Pdf)>, rx: &mpsc::Receiver<Msg>, emit: &impl Fn(PdfEvent)) -> Option<(u64, Pdf)> {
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
        let p = Pages::new(Place::Thread, move |e| { let _ = tx.send(e); });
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
        let p = Pages::new(Place::Thread, move |e| { let _ = tx.send(e); });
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
