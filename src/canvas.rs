//! Drawing for the small panels over the game (notice, FPS overlay), on the processor alone. Direct2D was left behind on
//! purpose: on the graphics card it keeps the whole driver in memory (60 MB), and its processor version (WARP) crashed
//! the program (27/12/2026). Text is laid out by DirectWrite and drawn here as shapes, with nothing in between.

use std::cell::RefCell;
use tiny_skia::{FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, Rect, Stroke, Transform};
use windows::core::{implement, Ref, Result, BOOL};
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows_numerics::Vector2;

/// 0xRRGGBB and opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ink(pub u32, pub f32);

fn paint(c: Ink) -> Paint<'static> {
    let mut p = Paint { anti_alias: true, ..Default::default() };
    p.set_color_rgba8((c.0 >> 16) as u8, (c.0 >> 8) as u8, c.0 as u8, (c.1.clamp(0.0, 1.0) * 255.0).round() as u8);
    p
}

pub struct Canvas(Pixmap);

impl Canvas {
    pub fn new(w: i32, h: i32) -> Result<Canvas> {
        Pixmap::new(w.max(1) as u32, h.max(1) as u32).map(Canvas).ok_or_else(|| E_FAIL.into())
    }

    fn fill(&mut self, p: Option<Path>, c: Ink) {
        if let Some(p) = p {
            self.0.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), None);
        }
    }
    fn stroke(&mut self, p: Option<Path>, c: Ink, width: f32) {
        if let Some(p) = p {
            self.0.stroke_path(&p, &paint(c), &Stroke { width, line_cap: LineCap::Butt, ..Default::default() }, Transform::identity(), None);
        }
    }

    pub fn fill_round(&mut self, r: [f32; 4], radius: f32, c: Ink) {
        self.fill(round(r, radius), c);
    }
    pub fn stroke_round(&mut self, r: [f32; 4], radius: f32, c: Ink, width: f32) {
        self.stroke(round(r, radius), c, width);
    }
    pub fn line(&mut self, a: (f32, f32), b: (f32, f32), c: Ink, width: f32) {
        let mut p = PathBuilder::new();
        p.move_to(a.0, a.1);
        p.line_to(b.0, b.1);
        self.stroke(p.finish(), c, width);
    }
    pub fn fill_circle(&mut self, at: (f32, f32), r: f32, c: Ink) {
        self.fill(PathBuilder::from_circle(at.0, at.1, r), c);
    }
    pub fn stroke_circle(&mut self, at: (f32, f32), r: f32, c: Ink, width: f32) {
        self.stroke(PathBuilder::from_circle(at.0, at.1, r), c, width);
    }

    /// `at` is the top left corner of the text.
    pub fn text(&mut self, t: &IDWriteTextLayout, at: (f32, f32), c: Ink) -> Result<()> {
        let shapes = std::rc::Rc::new(RefCell::new(PathBuilder::new()));
        let pen: IDWriteTextRenderer = Glyphs(shapes.clone()).into();
        unsafe { t.Draw(None, &pen, at.0, at.1)? };
        let p = shapes.take().finish();
        self.fill(p, c);
        Ok(())
    }

    /// Copies the picture to the memory of a 32-bit bitmap of the same size.
    ///
    /// # Safety
    /// `bits` must point to width x height x 4 writable bytes.
    pub unsafe fn copy_to(&self, bits: *mut u8) {
        let to = std::slice::from_raw_parts_mut(bits, self.0.data().len());
        for (t, s) in to.as_chunks_mut::<4>().0.iter_mut().zip(self.0.data().as_chunks::<4>().0) {
            *t = [s[2], s[1], s[0], s[3]];
        }
    }
}

/// Left, top, right, bottom.
fn round(r: [f32; 4], k: f32) -> Option<Path> {
    let [l, t, r, b] = r;
    let k = k.min((r - l) / 2.0).min((b - t) / 2.0);
    if k <= 0.0 {
        return Rect::from_ltrb(l, t, r, b).map(PathBuilder::from_rect);
    }
    // How far the handles of a curve go to look like a quarter of a circle.
    let h = k * (1.0 - 0.552_284_8);
    let mut p = PathBuilder::new();
    p.move_to(l + k, t);
    p.line_to(r - k, t);
    p.cubic_to(r - h, t, r, t + h, r, t + k);
    p.line_to(r, b - k);
    p.cubic_to(r, b - h, r - h, b, r - k, b);
    p.line_to(l + k, b);
    p.cubic_to(l + h, b, l, b - h, l, b - k);
    p.line_to(l, t + k);
    p.cubic_to(l, t + h, l + h, t, l + k, t);
    p.close();
    p.finish()
}

type Shapes = std::rc::Rc<RefCell<PathBuilder>>;

/// Receives the letters of a text, one stretch at a time.
#[implement(IDWriteTextRenderer)]
struct Glyphs(Shapes);

impl IDWritePixelSnapping_Impl for Glyphs_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const core::ffi::c_void) -> Result<BOOL> {
        Ok(BOOL(0))
    }
    fn GetCurrentTransform(&self, _: *const core::ffi::c_void, t: *mut DWRITE_MATRIX) -> Result<()> {
        unsafe { *t = DWRITE_MATRIX { m11: 1.0, m22: 1.0, ..Default::default() } };
        Ok(())
    }
    fn GetPixelsPerDip(&self, _: *const core::ffi::c_void) -> Result<f32> {
        Ok(1.0)
    }
}

impl IDWriteTextRenderer_Impl for Glyphs_Impl {
    fn DrawGlyphRun(&self, _: *const core::ffi::c_void, x: f32, y: f32, _: DWRITE_MEASURING_MODE, run: *const DWRITE_GLYPH_RUN, _: *const DWRITE_GLYPH_RUN_DESCRIPTION, _: Ref<windows::core::IUnknown>) -> Result<()> {
        unsafe {
            let r = &*run;
            let Some(face) = r.fontFace.as_ref() else { return Ok(()) };
            let sink: ID2D1SimplifiedGeometrySink = Outline { to: self.0.clone(), x, y }.into();
            let some = |p: *const f32| (!p.is_null()).then_some(p);
            face.GetGlyphRunOutline(r.fontEmSize, r.glyphIndices, some(r.glyphAdvances), (!r.glyphOffsets.is_null()).then_some(r.glyphOffsets), r.glyphCount, r.isSideways.as_bool(), r.bidiLevel % 2 == 1, &sink)
        }
    }
    fn DrawUnderline(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Ref<windows::core::IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn DrawStrikethrough(&self, _: *const core::ffi::c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Ref<windows::core::IUnknown>) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    /// The "…" of a text that was cut.
    fn DrawInlineObject(&self, _: *const core::ffi::c_void, x: f32, y: f32, o: Ref<IDWriteInlineObject>, sideways: BOOL, rtl: BOOL, _: Ref<windows::core::IUnknown>) -> Result<()> {
        let Some(o) = o.as_ref() else { return Ok(()) };
        let me: IDWriteTextRenderer = Glyphs(self.0.clone()).into();
        unsafe { o.Draw(None, &me, x, y, sideways.as_bool(), rtl.as_bool(), None) }
    }
}

/// The outline of the letters, moved to their place in the text.
#[implement(ID2D1SimplifiedGeometrySink)]
struct Outline {
    to: Shapes,
    x: f32,
    y: f32,
}

impl Outline {
    fn at(&self, p: &Vector2) -> (f32, f32) {
        (self.x + p.X, self.y + p.Y)
    }
}

impl ID2D1SimplifiedGeometrySink_Impl for Outline_Impl {
    fn SetFillMode(&self, _: D2D1_FILL_MODE) {}
    fn SetSegmentFlags(&self, _: D2D1_PATH_SEGMENT) {}
    fn BeginFigure(&self, p: &Vector2, _: D2D1_FIGURE_BEGIN) {
        let p = self.at(p);
        self.to.borrow_mut().move_to(p.0, p.1);
    }
    fn AddLines(&self, p: *const Vector2, n: u32) {
        for p in unsafe { std::slice::from_raw_parts(p, n as usize) } {
            let p = self.at(p);
            self.to.borrow_mut().line_to(p.0, p.1);
        }
    }
    fn AddBeziers(&self, b: *const D2D1_BEZIER_SEGMENT, n: u32) {
        for b in unsafe { std::slice::from_raw_parts(b, n as usize) } {
            let (a, c, d) = (self.at(&b.point1), self.at(&b.point2), self.at(&b.point3));
            self.to.borrow_mut().cubic_to(a.0, a.1, c.0, c.1, d.0, d.1);
        }
    }
    fn EndFigure(&self, _: D2D1_FIGURE_END) {
        self.to.borrow_mut().close();
    }
    fn Close(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;

    fn layout(text: &str, width: f32) -> (IDWriteTextLayout, DWRITE_TEXT_METRICS) {
        unsafe {
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let f = dw.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 16.0, w!("pt-BR")).unwrap();
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP).unwrap();
            let sign = dw.CreateEllipsisTrimmingSign(&f).unwrap();
            f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 }, &sign).unwrap();
            let t: Vec<u16> = text.encode_utf16().collect();
            let l = dw.CreateTextLayout(&t, &f, width, 100.0).unwrap();
            let mut m = DWRITE_TEXT_METRICS::default();
            l.GetMetrics(&mut m).unwrap();
            (l, m)
        }
    }

    /// Columns with something drawn: first and last.
    fn drawn(c: &Canvas) -> Option<(usize, usize)> {
        let w = c.0.width() as usize;
        let mut cols = (0..w).filter(|x| c.0.data().chunks_exact(w * 4).any(|row| row[x * 4 + 3] > 40));
        let first = cols.next()?;
        Some((first, cols.last().unwrap_or(first)))
    }

    #[test]
    fn text_lands_where_it_was_measured() {
        let (l, m) = layout("Gravação salva", 400.0);
        let mut c = Canvas::new(300, 40).unwrap();
        c.text(&l, (20.0, 5.0), Ink(0xFFFFFF, 1.0)).unwrap();
        let (a, b) = drawn(&c).unwrap();
        assert!((20..24).contains(&a) && (b as f32 - (20.0 + m.width)).abs() < 3.0, "{a} {b} {}", m.width);
    }

    #[test]
    fn long_text_is_cut_inside_its_space() {
        let (l, _) = layout("Um nome de arquivo comprido demais para caber aqui.mp4", 120.0);
        let mut c = Canvas::new(400, 40).unwrap();
        c.text(&l, (0.0, 0.0), Ink(0xFFFFFF, 1.0)).unwrap();
        let (_, b) = drawn(&c).unwrap();
        assert!((90..=121).contains(&b), "{b}");
    }

    #[test]
    fn shapes_and_colours() {
        let mut c = Canvas::new(20, 20).unwrap();
        c.fill_round([0.0, 0.0, 20.0, 20.0], 6.0, Ink(0x102030, 1.0));
        let mut b = vec![0u8; 20 * 20 * 4];
        unsafe { c.copy_to(b.as_mut_ptr()) };
        assert_eq!(&b[(10 * 20 + 10) * 4..][..4], &[0x30, 0x20, 0x10, 255]);
        assert_eq!(b[3], 0, "corner is cut");
    }
}
