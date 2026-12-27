//! On-screen notice in the style of a game recorder's overlay: "Clipe salvo", "Gravação iniciada", the crosshair
//! just picked by shortcut. A separate click-through window over the game; nothing touches the game itself.
//! It never takes focus, never shows in the taskbar or Alt+Tab, and is left out of screen captures (so it is not
//! in the clips it announces). It slides in (180 ms), stays, fades out (200 ms), then the window is hidden and its
//! bitmap freed: outside those few seconds it costs nothing.
use crate::platform::hinstance;
use std::time::Instant;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const IN_MS: f32 = 180.0;
pub const OUT_MS: f32 = 200.0;
/// How long a clip notice stays fully visible.
pub const HOLD_MS: u32 = 3200;
/// How long a crosshair-switch notice stays.
pub const SHORT_MS: u32 = 1500;
/// The check mark draws itself during this time after the notice appears.
const CHECK_MS: f32 = 320.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    /// Clip saved, recording saved.
    Ok,
    /// Recording started.
    Rec,
    /// Something failed.
    Error,
    /// Crosshair switched, crosshair on/off.
    Info,
}

#[derive(Clone)]
pub struct Notice {
    pub title: String,
    pub sub: String,
    pub kind: Kind,
    pub hold_ms: u32,
}

pub struct Toast {
    hwnd: HWND,
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    /// Bitmap of the card, kept only while the notice is on screen.
    mem: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    size: (i32, i32),
    notice: Option<Notice>,
    start: Instant,
    /// Where the card rests, and the edge it slides from (+1 right, -1 left).
    rest: (i32, i32),
    from: i32,
    shown: bool,
    corner: String,
}

unsafe extern "system" fn toast_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

fn rgb(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: ((hex >> 16) & 255) as f32 / 255.0, g: ((hex >> 8) & 255) as f32 / 255.0, b: (hex & 255) as f32 / 255.0, a }
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Opacity and slide progress (0 hidden … 1 at rest) at `ms` after the notice appeared; None once it is over.
pub fn phase(ms: f32, hold_ms: u32) -> Option<(f32, f32)> {
    let hold = hold_ms as f32;
    if ms < 0.0 {
        return Some((0.0, 0.0));
    }
    if ms < IN_MS {
        let e = ease_out(ms / IN_MS);
        return Some((e, e));
    }
    if ms < IN_MS + hold {
        return Some((1.0, 1.0));
    }
    let out = ms - IN_MS - hold;
    if out < OUT_MS {
        return Some((1.0 - ease_out(out / OUT_MS), 1.0));
    }
    None
}

impl Toast {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let class = WNDCLASSW { lpfnWndProc: Some(toast_proc), hInstance: hinstance(), lpszClassName: w!("CrosshairGreenDragonToast"), ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(crate::sys::overlay_exstyle(), w!("CrosshairGreenDragonToast"), w!("Crosshair Green Dragon Aviso"), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinstance()), None)?;
            // Capture exclusion follows the overlay's "hide from recordings" option (set_hidden_from_capture).
            let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(Toast {
                hwnd,
                d2d,
                dw,
                mem: HDC::default(),
                dib: HBITMAP::default(),
                old: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                size: (0, 0),
                notice: None,
                start: Instant::now(),
                rest: (0, 0),
                from: 1,
                shown: false,
                corner: "top-right".into(),
            })
        }
    }

    /// Shows a notice. A second one while the first is on screen replaces its content in place (no stacking, no
    /// second slide). Returns true while the caller must keep calling `tick` (about 60 times a second).
    /// Same rule as the overlay: excluded only while the user's "hide from recordings" option is on.
    pub fn set_hidden_from_capture(&self, hidden: bool) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, if hidden { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        }
    }

    pub fn show(&mut self, n: Notice, corner: &str) -> bool {
        let replacing = self.notice.is_some() && self.elapsed() < IN_MS + self.notice.as_ref().map_or(0.0, |o| o.hold_ms as f32);
        self.corner = corner.to_string();
        self.notice = Some(n);
        if replacing {
            // Keep it on screen: restart the hold right after the slide-in.
            self.start = Instant::now() - std::time::Duration::from_millis(IN_MS as u64);
        } else {
            self.start = Instant::now();
        }
        self.draw(if replacing { 1.0 } else { 0.0 });
        self.tick()
    }

    fn elapsed(&self) -> f32 {
        self.start.elapsed().as_secs_f32() * 1000.0
    }

    /// Advances the animation. Returns false when the notice is over (window hidden, bitmap freed).
    pub fn tick(&mut self) -> bool {
        let Some(n) = &self.notice else { return false };
        let ms = self.elapsed();
        let Some((alpha, slide)) = phase(ms, n.hold_ms) else {
            self.finish();
            return false;
        };
        // The check mark draws itself during its first instants; after that the bitmap stays as it is.
        if n.kind == Kind::Ok && ms < CHECK_MS + 40.0 {
            self.draw((ms / CHECK_MS).min(1.0));
        }
        let s = crate::sys::dpi_scale();
        let dx = ((1.0 - slide) * 28.0 * s) as i32 * self.from;
        self.present((self.rest.0 + dx, self.rest.1), (alpha * 255.0).round() as u8);
        true
    }

    fn finish(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.shown = false;
        self.notice = None;
        self.free();
    }

    fn free(&mut self) {
        unsafe {
            if !self.dib.is_invalid() {
                SelectObject(self.mem, self.old);
                let _ = DeleteObject(self.dib.into());
                self.dib = HBITMAP::default();
            }
            if !self.mem.is_invalid() {
                let _ = DeleteDC(self.mem);
                self.mem = HDC::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.size = (0, 0);
    }

    fn present(&mut self, pos: (i32, i32), alpha: u8) {
        if self.dib.is_invalid() {
            return;
        }
        unsafe {
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&POINT { x: pos.0, y: pos.1 }),
                Some(&SIZE { cx: self.size.0, cy: self.size.1 }),
                Some(self.mem),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            if !self.shown {
                // Background test mode keeps it off the screen (a test copy must not draw over a game).
                if !crate::sys::background() {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                crate::sys::raise_overlay(self.hwnd);
                self.shown = true;
            }
        }
    }

    fn text_format(&self, size: f32, weight: DWRITE_FONT_WEIGHT) -> windows::core::Result<IDWriteTextFormat> {
        unsafe {
            let f = self.dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("pt-BR"))?;
            // One line, cut with "…" when too long.
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
            if let Ok(sign) = self.dw.CreateEllipsisTrimmingSign(&f) {
                let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
                let _ = f.SetTrimming(&trim, &sign);
            }
            Ok(f)
        }
    }

    /// Renders the card into its bitmap. `check` is how much of the check mark is drawn (0…1).
    fn draw(&mut self, check: f32) {
        let _ = self.try_draw(check);
    }

    fn try_draw(&mut self, check: f32) -> windows::core::Result<()> {
        let Some(n) = self.notice.clone() else { return Ok(()) };
        let s = crate::sys::dpi_scale();
        let short = n.kind == Kind::Info;
        let (w, h) = (((if short { 300.0 } else { 360.0 }) * s).round() as i32, ((if short { 58.0 } else { 70.0 }) * s).round() as i32);
        let (accent, icon_bg) = match n.kind {
            Kind::Ok => (0x2ecc71, 0x2ecc71),
            Kind::Rec => (0xff5d5d, 0xff5d5d),
            Kind::Error => (0xff5d5d, 0xff5d5d),
            Kind::Info => (0x2ecc71, 0x2ecc71),
        };
        unsafe {
            if self.size != (w, h) || self.dib.is_invalid() {
                self.free();
                let screen = GetDC(None);
                self.mem = CreateCompatibleDC(Some(screen));
                ReleaseDC(None, screen);
                let bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
                    ..Default::default()
                };
                let mut bits = std::ptr::null_mut();
                self.dib = CreateDIBSection(Some(self.mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
                self.bits = bits as *mut u8;
                self.old = SelectObject(self.mem, self.dib.into());
                self.size = (w, h);
            }
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                // On the processor: the card would load its whole driver in here (60 MB) and compete with the game.
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = self.d2d.CreateDCRenderTarget(&props)?;
            rt.BindDC(self.mem, &RECT { left: 0, top: 0, right: w, bottom: h })?;
            rt.BeginDraw();
            rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let (wf, hf) = (w as f32, h as f32);
            // card
            let card = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: 0.5, top: 0.5, right: wf - 0.5, bottom: hf - 0.5 }, radiusX: 12.0 * s, radiusY: 12.0 * s };
            rt.FillRoundedRectangle(&card, &rt.CreateSolidColorBrush(&rgb(0x111312, 0.94), None)?);
            rt.DrawRoundedRectangle(&card, &rt.CreateSolidColorBrush(&rgb(accent, 0.55), None)?, 1.0 * s.max(1.0), None);
            // thin accent bar on the leading edge
            let bar = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: 6.0 * s, top: 14.0 * s, right: 9.0 * s, bottom: hf - 14.0 * s }, radiusX: 1.5 * s, radiusY: 1.5 * s };
            rt.FillRoundedRectangle(&bar, &rt.CreateSolidColorBrush(&rgb(accent, 0.95), None)?);
            // icon tile
            let ic = (if short { 34.0 } else { 42.0 }) * s;
            let (ix, iy) = (18.0 * s, (hf - ic) / 2.0);
            let tile = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: ix, top: iy, right: ix + ic, bottom: iy + ic }, radiusX: 10.0 * s, radiusY: 10.0 * s };
            rt.FillRoundedRectangle(&tile, &rt.CreateSolidColorBrush(&rgb(icon_bg, 0.16), None)?);
            let pen = rt.CreateSolidColorBrush(&rgb(accent, 1.0), None)?;
            let (cx, cy) = (ix + ic / 2.0, iy + ic / 2.0);
            let u = ic / 42.0;
            let stroke = 2.0 * s;
            let v = |x: f32, y: f32| windows_numerics::Vector2 { X: cx + x * u, Y: cy + y * u };
            match n.kind {
                Kind::Info => {
                    // crosshair glyph
                    let r = 9.0 * u;
                    rt.DrawEllipse(&D2D1_ELLIPSE { point: v(0.0, 0.0), radiusX: r, radiusY: r }, &pen, stroke, None);
                    for (a, b) in [((0.0, -14.0), (0.0, -5.0)), ((0.0, 5.0), (0.0, 14.0)), ((-14.0, 0.0), (-5.0, 0.0)), ((5.0, 0.0), (14.0, 0.0))] {
                        rt.DrawLine(v(a.0, a.1), v(b.0, b.1), &pen, stroke, None);
                    }
                    rt.FillEllipse(&D2D1_ELLIPSE { point: v(0.0, 0.0), radiusX: 1.8 * u, radiusY: 1.8 * u }, &pen);
                }
                _ => {
                    // camera: body, lens, viewfinder bump
                    let body = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: cx - 12.0 * u, top: cy - 7.0 * u, right: cx + 12.0 * u, bottom: cy + 9.0 * u }, radiusX: 3.0 * u, radiusY: 3.0 * u };
                    rt.DrawRoundedRectangle(&body, &pen, stroke, None);
                    rt.DrawLine(v(-5.0, -7.0), v(-3.0, -10.5), &pen, stroke, None);
                    rt.DrawLine(v(-3.0, -10.5), v(3.0, -10.5), &pen, stroke, None);
                    rt.DrawLine(v(3.0, -10.5), v(5.0, -7.0), &pen, stroke, None);
                    rt.DrawEllipse(&D2D1_ELLIPSE { point: v(0.0, 1.0), radiusX: 4.6 * u, radiusY: 4.6 * u }, &pen, stroke, None);
                    // badge: check (saved), dot (recording), "!" (error)
                    let (bx, by, br) = (11.0, 10.0, 7.0);
                    rt.FillEllipse(&D2D1_ELLIPSE { point: v(bx, by), radiusX: br * u, radiusY: br * u }, &rt.CreateSolidColorBrush(&rgb(0x111312, 1.0), None)?);
                    rt.FillEllipse(&D2D1_ELLIPSE { point: v(bx, by), radiusX: (br - 1.2) * u, radiusY: (br - 1.2) * u }, &pen);
                    let ink = rt.CreateSolidColorBrush(&rgb(0x0b0d0c, 1.0), None)?;
                    match n.kind {
                        Kind::Ok => {
                            // the check draws itself: first leg, then the long leg
                            let (a, b, c) = ((bx - 3.2, by + 0.2), (bx - 0.8, by + 2.6), (bx + 3.4, by - 2.4));
                            let l1 = (b.0 - a.0).hypot(b.1 - a.1);
                            let l2 = (c.0 - b.0).hypot(c.1 - b.1);
                            let d = check.clamp(0.0, 1.0) * (l1 + l2);
                            let st = 1.9 * s;
                            if d > 0.0 {
                                let k = (d / l1).min(1.0);
                                rt.DrawLine(v(a.0, a.1), v(a.0 + (b.0 - a.0) * k, a.1 + (b.1 - a.1) * k), &ink, st, None);
                            }
                            if d > l1 {
                                let k = ((d - l1) / l2).min(1.0);
                                rt.DrawLine(v(b.0, b.1), v(b.0 + (c.0 - b.0) * k, b.1 + (c.1 - b.1) * k), &ink, st, None);
                            }
                        }
                        Kind::Rec => {
                            rt.FillEllipse(&D2D1_ELLIPSE { point: v(bx, by), radiusX: 2.6 * u, radiusY: 2.6 * u }, &ink);
                        }
                        _ => {
                            rt.DrawLine(v(bx, by - 3.6), v(bx, by + 0.8), &ink, 2.0 * s, None);
                            rt.FillEllipse(&D2D1_ELLIPSE { point: v(bx, by + 3.2), radiusX: 1.1 * u, radiusY: 1.1 * u }, &ink);
                        }
                    }
                }
            }
            // text
            let tx = ix + ic + 14.0 * s;
            let tw = wf - tx - 16.0 * s;
            let title_f = self.text_format((if short { 14.0 } else { 15.0 }) * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let sub_f = self.text_format(12.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            let lay = |t: &str, f: &IDWriteTextFormat| -> windows::core::Result<(IDWriteTextLayout, f32)> {
                let wide: Vec<u16> = t.encode_utf16().collect();
                let l = self.dw.CreateTextLayout(&wide, f, tw.max(10.0), 200.0)?;
                let mut m = DWRITE_TEXT_METRICS::default();
                let _ = l.GetMetrics(&mut m);
                Ok((l, m.height))
            };
            let (tl, th) = lay(&n.title, &title_f)?;
            let sub = if n.sub.is_empty() { None } else { Some(lay(&n.sub, &sub_f)?) };
            let total = th + sub.as_ref().map_or(0.0, |s2| s2.1 + 1.0 * s);
            let ty = (hf - total) / 2.0;
            let title_col = if n.kind == Kind::Error { 0xffb4b4 } else { 0xeaf4ee };
            rt.DrawTextLayout(windows_numerics::Vector2 { X: tx, Y: ty }, &tl, &rt.CreateSolidColorBrush(&rgb(title_col, 1.0), None)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
            if let Some((sl, _)) = &sub {
                rt.DrawTextLayout(windows_numerics::Vector2 { X: tx, Y: ty + th + 1.0 * s }, sl, &rt.CreateSolidColorBrush(&rgb(0x93b9a6, 1.0), None)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
            rt.EndDraw(None, None)?;
            // position: corner of the primary monitor's work area, 24 px from the edges
            let mut wa = RECT::default();
            let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
            let m = (24.0 * s).round() as i32;
            let right = self.corner.contains("right");
            let x = if right { wa.right - w - m } else { wa.left + m };
            let y = if self.corner.contains("bottom") { wa.bottom - h - m } else { wa.top + m };
            self.rest = (x, y);
            self.from = if right { 1 } else { -1 };
        }
        if crate::sys::background() {
            self.dump();
        }
        Ok(())
    }

    /// Background test mode: the card is never put on screen, so it is written to a PNG the tests can look at.
    fn dump(&self) {
        if self.bits.is_null() {
            return;
        }
        // Drawing through a DC is batched by GDI: flush it before reading the bitmap's memory.
        unsafe {
            let _ = GdiFlush();
        }
        let (w, h) = (self.size.0 as u32, self.size.1 as u32);
        let src = unsafe { std::slice::from_raw_parts(self.bits, (w * h * 4) as usize) };
        let mut rgba = Vec::with_capacity(src.len());
        for p in src.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
        if let Some(size) = tiny_skia::IntSize::from_wh(w, h) {
            if let Some(pm) = tiny_skia::Pixmap::from_vec(rgba, size) {
                let dir = std::env::var("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_default().join("CrosshairGreenDragon");
                let _ = pm.save_png(dir.join("toast-last.png"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_follow_the_timeline() {
        assert_eq!(phase(0.0, HOLD_MS), Some((0.0, 0.0)));
        let (a, s) = phase(IN_MS / 2.0, HOLD_MS).unwrap();
        assert!(a > 0.5 && a < 1.0 && s == a, "ease-out passes the middle early");
        assert_eq!(phase(IN_MS + 1000.0, HOLD_MS), Some((1.0, 1.0)));
        let (a, s) = phase(IN_MS + HOLD_MS as f32 + OUT_MS / 2.0, HOLD_MS).unwrap();
        assert!(a > 0.0 && a < 0.5 && s == 1.0, "fades out in place");
        assert_eq!(phase(IN_MS + HOLD_MS as f32 + OUT_MS + 1.0, HOLD_MS), None);
        // total on screen: 180 + 3200 + 200 = 3.58 s
        assert!(phase(3579.0, HOLD_MS).is_some() && phase(3581.0, HOLD_MS).is_none());
    }
}
