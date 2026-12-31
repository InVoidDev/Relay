//! Draws the pages of a PDF document, on a thread of its own.

use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;

/// Larger requests are drawn smaller, to bound memory.
const MAX_PIXELS: f32 = 24e6;
const MAX_SIDE: f32 = 8000.0;

enum Msg { Load(u64, Vec<u8>), Want(Vec<(usize, f32)>) }

pub enum PdfEvent {
    /// Page sizes in points, for the document loaded as `version`.
    Loaded { version: u64, pages: Vec<(f32, f32)> },
    /// `scale` is the one asked for, in pixels per point.
    Page { version: u64, page: usize, scale: f32, width: u32, height: u32, rgba: Vec<u8> },
    Failed { version: u64, error: String },
}

/// A document being shown. Dropping it ends its thread.
pub struct Pages { tx: mpsc::Sender<Msg> }

impl Pages {
    pub fn new(emit: impl Fn(PdfEvent) + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new().name("pdf".into()).stack_size(16 << 20).spawn(move || run(rx, emit)).expect("cannot start a thread");
        Self { tx }
    }
    pub fn load(&self, version: u64, data: Vec<u8>) { let _ = self.tx.send(Msg::Load(version, data)); }
    /// Asks for pages, most urgent first. Replaces requests not yet drawn.
    pub fn want(&self, pages: Vec<(usize, f32)>) { let _ = self.tx.send(Msg::Want(pages)); }
}

fn run(rx: mpsc::Receiver<Msg>, emit: impl Fn(PdfEvent)) {
    let mut next = None;
    loop {
        let (version, data) = match next.take() {
            Some(l) => l,
            None => match rx.recv() { Ok(Msg::Load(v, d)) => (v, d), Ok(Msg::Want(_)) => continue, Err(_) => return },
        };
        // A damaged document must not take the preview down.
        let r = catch_unwind(AssertUnwindSafe(|| serve(version, data, &rx, &emit)));
        match r {
            Ok(Some(l)) => next = Some(l),
            Ok(None) => return,
            Err(_) => emit(PdfEvent::Failed { version, error: "This document could not be displayed.".into() }),
        }
    }
}

/// Draws one document until the next arrives, which is returned.
fn serve(version: u64, data: Vec<u8>, rx: &mpsc::Receiver<Msg>, emit: &impl Fn(PdfEvent)) -> Option<(u64, Vec<u8>)> {
    let mut queue: Vec<(usize, f32)> = Vec::new();
    let pdf = Pdf::new(data);
    match &pdf {
        Ok(p) => emit(PdfEvent::Loaded { version, pages: p.pages().iter().map(|p| p.render_dimensions()).collect() }),
        Err(_) => emit(PdfEvent::Failed { version, error: "This is not a readable PDF document.".into() }),
    }
    let cache = RenderCache::new();
    loop {
        let m = if queue.is_empty() { Some(rx.recv().ok()?) } else { match rx.try_recv() { Ok(m) => Some(m), Err(mpsc::TryRecvError::Empty) => None, Err(_) => return None } };
        match m {
            Some(Msg::Load(v, d)) => return Some((v, d)),
            Some(Msg::Want(q)) => { queue = q; continue; }
            None => {}
        }
        let (page, scale) = queue.remove(0);
        let Some(p) = pdf.as_ref().ok().and_then(|d| d.pages().get(page)) else { continue };
        let (w, h) = p.render_dimensions();
        let k = scale.min((MAX_PIXELS / (w * h)).sqrt()).min(MAX_SIDE / w.max(h)).max(0.01);
        let s = PixmapSettings { x_scale: k, y_scale: k, bg_color: WHITE };
        // Hinting distorts text that is meant to look like print.
        let set = RenderSettings { hinting: false, ..Default::default() };
        let img = render(p, &cache, &InterpreterSettings::default(), &set, &s);
        emit(PdfEvent::Page { version, page, scale, width: img.width() as u32, height: img.height() as u32, rgba: img.data_as_u8_slice().to_vec() });
    }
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
        p.load(1, b"nonsense".to_vec());
        assert!(matches!(next(), PdfEvent::Failed { version: 1, .. }));
        p.load(2, sample());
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
}
