//! Decodes pictures, and draws SVG documents.

use anyrender::ImageRenderer;
use anyrender_svg::usvg::{self, fontdb};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use hayro::vello_cpu::kurbo::Affine;
use image::{DynamicImage, ImageDecoder, ImageError, ImageReader, Limits};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, LazyLock};

/// Memory a picture may take while it is being decoded.
const MAX_MEMORY: u64 = 1 << 30;
/// Larger drawings of an SVG are enlarged from this many pixels.
const MAX_PIXELS: f32 = 16e6;

/// Pixels with premultiplied alpha.
pub struct Pixels { pub width: u32, pub height: u32, pub rgba: Vec<u8> }

pub struct Picture {
    pub pixels: Pixels,
    /// The size in the file; the pixels may be fewer.
    pub size: (u32, u32),
    pub format: &'static str,
    pub transparent: bool,
}

/// Decodes a picture, reduced so that no side is longer than `side`.
pub fn decode(data: &[u8], side: u32) -> Result<Picture, String> {
    catch_unwind(AssertUnwindSafe(|| decode_inner(data, side))).unwrap_or_else(|_| Err("This picture is damaged.".into()))
}

fn decode_inner(data: &[u8], side: u32) -> Result<Picture, String> {
    let explain = |e: ImageError| match e {
        ImageError::Limits(_) => "This picture is too large to be shown.".to_owned(),
        ImageError::Unsupported(e) => format!("This kind of picture is not supported: {e}"),
        e => format!("This picture is damaged: {e}"),
    };
    let mut r = ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
    let Some(f) = r.format() else { return Err("This is not a picture in a known format.".into()) };
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_MEMORY);
    r.limits(limits);
    let mut d = r.into_decoder().map_err(explain)?;
    // Checked before a single pixel is decoded.
    let (w, h) = d.dimensions();
    if d.total_bytes() > MAX_MEMORY { return Err(format!("This picture is too large to be shown ({w} × {h} pixels).")); }
    let turn = d.orientation().ok();
    let mut i = DynamicImage::from_decoder(d).map_err(explain)?;
    if i.width().max(i.height()) > side { i = i.resize(side, side, image::imageops::FilterType::Triangle); }
    if let Some(t) = turn { i.apply_orientation(t); }
    let turned = (i.width() > i.height()) != (w > h) && w != h;
    let mut p = i.into_rgba8();
    let mut transparent = false;
    for c in p.pixels_mut() {
        let a = c.0[3] as u32;
        if a < 255 { transparent = true; for x in &mut c.0[..3] { *x = ((*x as u32 * a + 127) / 255) as u8; } }
    }
    let name = f.extensions_str().first().copied().unwrap_or("");
    Ok(Picture { size: if turned { (h, w) } else { (w, h) }, format: match name { "jpg" | "jfif" => "JPEG", "png" => "PNG", "gif" => "GIF", "webp" => "WebP", "bmp" => "BMP", "ico" => "ICO", "tiff" | "tif" => "TIFF", n => n }, transparent, pixels: Pixels { width: p.width(), height: p.height(), rgba: p.into_raw() } })
}

/// Points names such as `sans-serif` to fonts that are installed; otherwise
/// text using them would silently be missing.
fn generic_fonts(d: &mut fontdb::Database) {
    let first = |d: &fontdb::Database, names: &[&str], mono: bool| {
        let has = |n: &str| d.faces().any(|f| f.families.iter().any(|x| x.0 == n));
        names.iter().find(|n| has(n)).map(|n| n.to_string())
            .or_else(|| d.faces().filter(|f| f.monospaced == mono && f.style == fontdb::Style::Normal).chain(d.faces()).next().map(|f| f.families[0].0.clone()))
    };
    let sans = first(d, &["Arial", "Helvetica", "Liberation Sans", "Noto Sans", "DejaVu Sans", "Segoe UI"], false);
    let serif = first(d, &["Times New Roman", "Times", "Liberation Serif", "Noto Serif", "DejaVu Serif", "Georgia"], false);
    let mono = first(d, &["Courier New", "Menlo", "Liberation Mono", "Noto Sans Mono", "DejaVu Sans Mono", "Consolas"], true);
    if let Some(f) = sans { d.set_sans_serif_family(&f); d.set_cursive_family(&f); d.set_fantasy_family(f); }
    if let Some(f) = serif { d.set_serif_family(f); }
    if let Some(f) = mono { d.set_monospace_family(f); }
}

/// A parsed SVG document. It contains no scripts, and nothing outside of the
/// file was loaded for it.
pub struct Svg { tree: usvg::Tree }

impl Svg {
    pub fn parse(text: &str) -> Result<Self, String> {
        static FONTS: LazyLock<Arc<fontdb::Database>> = LazyLock::new(|| { let mut d = fontdb::Database::new(); d.load_system_fonts(); generic_fonts(&mut d); Arc::new(d) });
        let fonts = usvg::FontdbResolver::new(|| FONTS.clone());
        let resolvers = usvg::Resolvers {
            // Pictures inside the file are fine; paths and addresses are not followed.
            image_href: usvg::ImageHrefResolver { resolve_data: usvg::ImageHrefResolver::default_data_resolver(), resolve_string: Box::new(|_, _, _| None) },
            font: &fonts,
        };
        let r = catch_unwind(AssertUnwindSafe(|| usvg::Tree::from_str(text, &usvg::Options { font_family: "serif".into(), ..Default::default() }, &resolvers)));
        match r { Ok(Ok(tree)) => Ok(Self { tree }), Ok(Err(e)) => Err(format!("This drawing has an error: {e}")), Err(_) => Err("This drawing could not be read.".into()) }
    }
    /// Width and height in CSS pixels.
    pub fn size(&self) -> (f32, f32) { let s = self.tree.size(); (s.width(), s.height()) }
    /// Draws at `scale` pixels per CSS pixel, or less for very large results.
    pub fn draw(&self, scale: f32) -> Result<Pixels, String> {
        let (w, h) = self.size();
        let k = scale.min((MAX_PIXELS / (w * h)).sqrt()).min(8000.0 / w.max(h));
        let (width, height) = (((w * k).round() as u32).max(1), ((h * k).round() as u32).max(1));
        let mut rgba = Vec::new();
        catch_unwind(AssertUnwindSafe(|| VelloCpuImageRenderer::new(width, height).render_to_vec(|s| anyrender_svg::render_svg_tree(s, &self.tree, Affine::scale(k as f64)), &mut rgba))).map_err(|_| "This drawing could not be displayed.".to_owned())?;
        Ok(Pixels { width, height, rgba })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgba, RgbaImage};

    #[test]
    fn common_formats_are_decoded_and_reduced() {
        let mut i = RgbaImage::from_pixel(40, 20, Rgba([200, 100, 50, 255]));
        i.put_pixel(0, 0, Rgba([255, 255, 255, 0]));
        for (f, name, alpha) in [(ImageFormat::Png, "PNG", true), (ImageFormat::Jpeg, "JPEG", false), (ImageFormat::WebP, "WebP", true), (ImageFormat::Gif, "GIF", true), (ImageFormat::Bmp, "BMP", true), (ImageFormat::Ico, "ICO", true), (ImageFormat::Tiff, "TIFF", true)] {
            let mut out = Cursor::new(Vec::new());
            let d = DynamicImage::ImageRgba8(i.clone());
            if alpha { d.write_to(&mut out, f) } else { DynamicImage::ImageRgb8(d.to_rgb8()).write_to(&mut out, f) }.unwrap();
            let data = out.into_inner();
            let p = decode(&data, 1000).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((p.size, p.format, p.transparent), ((40, 20), name, alpha));
            let c = &p.pixels.rgba[(10 * 40 + 20) * 4..][..4];
            assert!((c[0] as i32 - 200).abs() < 6 && c[3] == 255, "{name}: {c:?}");
            let small = decode(&data, 10).unwrap();
            assert_eq!((small.pixels.width, small.pixels.height, small.size), (10, 5, (40, 20)));
            assert!(decode(&data[..data.len() / 2], 1000).is_err() || matches!(name, "GIF" | "JPEG" | "TIFF" | "BMP" | "ICO"), "{name}");
        }
        assert!(decode(b"no picture at all", 100).is_err_and(|e| e.contains("not a picture")));
        assert!(decode(b"\x89PNG\r\n\x1a\nbroken", 100).is_err_and(|e| e.contains("damaged")));
        // A tiny file that claims to be gigantic.
        let mut bomb = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
        bomb.extend(60000u32.to_le_bytes()); bomb.extend(60000u32.to_le_bytes()); bomb.extend([1, 0, 24, 0]); bomb.extend([0; 24]);
        assert!(decode(&bomb, 100).is_err_and(|e| e.contains("too large")));
    }

    #[test]
    fn drawings_are_isolated() {
        let dir = std::env::temp_dir().join(format!("relay-svg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("red.png");
        RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255])).save(&file).unwrap();
        let svg = format!("<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' width='20' height='10'><script>while(true){{}}</script>\
            <rect width='10' height='10' fill='#00f'/><image xlink:href='{}' x='10' width='10' height='10'/></svg>", file.display());
        let s = Svg::parse(&svg).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(s.size(), (20.0, 10.0));
        let p = s.draw(2.0).unwrap();
        assert_eq!((p.width, p.height), (40, 20));
        let at = |x: usize| p.rgba[(10 * 40 + x) * 4..][..4].to_vec();
        assert_eq!((at(10), at(30)), (vec![0, 0, 255, 255], vec![0; 4]), "the file next to it was not read");
        for f in ["", "font-family='sans-serif'", "font-family='monospace'", "font-family='No Such Font'"] {
            let s = Svg::parse(&format!("<svg xmlns='http://www.w3.org/2000/svg' width='60' height='20'><text y='15' {f}>Text</text></svg>")).unwrap().draw(1.0).unwrap();
            assert!(s.rgba.iter().any(|b| *b > 0), "text is drawn with {f:?}");
        }
        assert!(Svg::parse("<svg").is_err());
        let huge = Svg::parse("<svg xmlns='http://www.w3.org/2000/svg' width='100000' height='100000'/>").unwrap().draw(1.0).unwrap();
        assert!(huge.width * huge.height <= MAX_PIXELS as u32);
    }
}
