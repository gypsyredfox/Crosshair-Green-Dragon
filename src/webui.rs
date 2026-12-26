//! The settings window. It has no system title bar: the page draws its own, and a thin native
//! border around the page provides resizing. WebView2 exists only while this window is open,
//! so closing it frees the browser processes.
use crate::platform::{app_icon, hinstance, wide};
use std::cell::RefCell;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{w, Interface, HSTRING, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, HBRUSH};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

const PAGE: &[u8] = include_bytes!("ui/index.html");
const LOGO: &[u8] = include_bytes!("../assets/logo.png");
const HOME: &str = "https://crosshairgreendragon.local/index.html";
/// Page background, shown in the resize border and before the page paints.
const BACKGROUND: (u8, u8, u8) = (0x09, 0x0D, 0x0B);
const BORDER_DIP: i32 = 5;

#[derive(Default)]
struct Ui {
    hwnd: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui::default());
}

fn border(hwnd: HWND) -> i32 {
    BORDER_DIP * unsafe { GetDpiForWindow(hwnd) } as i32 / 96
}

fn on_size(hwnd: HWND) {
    let ctl = UI.with(|u| u.borrow().controller.clone());
    if let Some(ctl) = ctl {
        let mut r = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut r);
            if !IsZoomed(hwnd).as_bool() {
                let b = border(hwnd);
                r = RECT { left: b, top: b, right: r.right - b, bottom: r.bottom - b };
            }
            // Coming back: the page gets ready out of sight, while the window shows how it was.
            if AWAITING.with(|a| a.get()).is_some_and(|a| a.covered) {
                let w = r.right + border(hwnd);
                r.left += w;
                r.right += w;
            }
            let _ = ctl.SetBounds(r);
        }
    }
}

/// The page is being prepared: the window is hidden from view, or covered by the picture of how it was.
#[derive(Clone, Copy)]
struct Awaiting {
    since: std::time::Instant,
    covered: bool,
}

thread_local! {
    /// Since when the picture of the window is being taken, and the page it shows.
    static PICTURING: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    static WHERE: RefCell<String> = const { RefCell::new(String::new()) };
    static AWAITING: std::cell::Cell<Option<Awaiting>> = const { std::cell::Cell::new(None) };
    /// How the window looked when the engine was closed. Kept as PNG (a few hundred KB) and opened only to draw it.
    static COVER: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

fn cloak(hwnd: HWND, on: bool) {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    let v = windows::core::BOOL::from(on);
    unsafe {
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CLOAK, &v as *const _ as *const _, 4);
    }
}

/// The page is drawn: now it can be seen. Never a blank window first.
pub fn painted() {
    let Some(a) = AWAITING.with(|a| a.take()) else { return };
    let h = hwnd();
    if a.covered {
        on_size(h);
        COVER.with(|c| *c.borrow_mut() = None);
    } else {
        cloak(h, false);
    }
}

/// Draws the picture of the last page over the whole window. False when there is none.
unsafe fn draw_cover(hwnd: HWND, dc: windows::Win32::Graphics::Gdi::HDC) -> bool {
    use windows::Win32::Graphics::Gdi::*;
    COVER.with(|c| {
        let c = c.borrow();
        let Some(pm) = c.as_ref().and_then(|png| tiny_skia::Pixmap::decode_png(png).ok()) else { return false };
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let mut px = pm.take();
        px.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        let (bg_r, bg_g, bg_b) = BACKGROUND;
        let brush = CreateSolidBrush(COLORREF(bg_r as u32 | (bg_g as u32) << 8 | (bg_b as u32) << 16));
        FillRect(dc, &r, brush);
        let _ = DeleteObject(brush.into());
        let b = if IsZoomed(hwnd).as_bool() { 0 } else { border(hwnd) };
        let info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        SetStretchBltMode(dc, HALFTONE);
        StretchDIBits(dc, b, b, r.right - 2 * b, r.bottom - 2 * b, 0, 0, w, h, Some(px.as_ptr() as *const _), &info, DIB_RGB_COLORS, SRCCOPY);
        true
    })
}

fn hit_test(hwnd: HWND, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
        if IsZoomed(hwnd).as_bool() {
            return LRESULT(HTCLIENT as isize);
        }
    }
    let b = border(hwnd);
    let (left, right, top, bottom) = (x < r.left + b, x >= r.right - b, y < r.top + b, y >= r.bottom - b);
    let code = match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => HTCLIENT,
    };
    LRESULT(code as isize)
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Background test mode: this window must never become the active one. Clicks do not activate it, and
    // if it is activated anyway (the browser control asks for focus), focus goes straight back.
    if crate::sys::background() {
        match m {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_ACTIVATE if (wp.0 & 0xFFFF) != 0 => {
                crate::sys::give_back_foreground();
                return LRESULT(0);
            }
            WM_NCACTIVATE => return LRESULT(1),
            _ => {}
        }
    }
    match m {
        // Removes the system frame while keeping snap, shadow and the maximize animation.
        WM_NCCALCSIZE if wp.0 != 0 => {
            if IsZoomed(h).as_bool() {
                let params = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let dpi = GetDpiForWindow(h);
                let f = windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let r = &mut params.rgrc[0];
                r.left += f;
                r.top += f;
                r.right -= f;
                r.bottom -= f;
            }
            LRESULT(0)
        }
        WM_NCHITTEST => hit_test(h, lp),
        WM_ERASEBKGND if draw_cover(h, windows::Win32::Graphics::Gdi::HDC(wp.0 as *mut _)) => LRESULT(1),
        // Back in use: before anything is drawn, so there is no blank page.
        WM_ACTIVATE if (wp.0 & 0xFFFF) != 0 => {
            wake();
            DefWindowProcW(h, m, wp, lp)
        }
        WM_SIZE => {
            if wp.0 as u32 != SIZE_MINIMIZED {
                wake();
            }
            on_size(h);
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = &mut *(lp.0 as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT { x: 1040, y: 680 };
            LRESULT(0)
        }
        WM_CLOSE => {
            crate::app::on_window_close();
            LRESULT(0)
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

/// Seconds without the window in use before the interface gives its memory back.
const REST_AFTER: u32 = 10;
/// Seconds until the browser engine is closed altogether (the window stays, and the page comes back when it is used).
const UNLOAD_AFTER: u32 = 30;

thread_local! {
    static UNUSED_FOR: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Page to go back to; Some while the engine is closed or just coming back.
    static UNLOADED: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Called once a second. A window left open behind a game, or minimized, keeps only what it needs: first the browser
/// engine is told to shrink (a minimized page also stops drawing), then it is closed. Using the window brings it back.
pub fn rest_when_unused() {
    if !is_open() {
        return;
    }
    // A page that never said it was ready is shown anyway.
    if AWAITING.with(|a| a.get()).is_some_and(|a| a.since.elapsed().as_secs() >= 6) {
        painted();
    }
    // A window wholly covered by a game may never draw its picture: the memory is freed without it.
    if PICTURING.with(|p| p.get()).is_some_and(|t| t.elapsed().as_secs() >= 3) {
        PICTURING.with(|p| p.set(None));
        COVER.with(|c| *c.borrow_mut() = None);
        finish_unload(&WHERE.with(|w| w.borrow().clone()));
    }
    let h = hwnd();
    if unsafe { GetForegroundWindow() } == h {
        wake();
        return;
    }
    let n = UNUSED_FOR.with(|u| {
        u.set(u.get().saturating_add(1));
        u.get()
    });
    if n == REST_AFTER {
        set_resting(true);
    }
    // The page answers "rest" only when nothing would be lost (no editor open, no download, no question pending),
    // so it is asked again every half minute. The test copy is never in front: it only unloads when a test asks.
    if n % UNLOAD_AFTER == 0 && (!crate::sys::background() || std::env::var("CGD_TEST_REST").is_ok()) {
        post(r#"{"ev":"mayRest"}"#.into());
    }
}

/// Closes the browser engine and keeps the window, if it is still unused.
pub fn unload(page: &str) {
    if UNUSED_FOR.with(|u| u.get()) < REST_AFTER {
        return;
    }
    // First a picture of the window, to show in its place. A minimized one does not draw: it comes back once it is ready.
    let web = UI.with(|u| u.borrow().webview.clone()).filter(|_| unsafe { !IsIconic(hwnd()).as_bool() });
    if let (Some(web), Some(stream)) = (web, unsafe { SHCreateMemStream(None) }) {
        let (at, picture) = (page.to_string(), stream.clone());
        let done = CapturePreviewCompletedHandler::create(Box::new(move |r| {
            // Took too long and the engine was closed without it.
            if PICTURING.with(|p| p.take()).is_none() {
                return Ok(());
            }
            let png = r.ok().and_then(|_| unsafe { read_all(&picture) });
            COVER.with(|c| *c.borrow_mut() = png);
            finish_unload(&at);
            Ok(())
        }));
        PICTURING.with(|p| p.set(Some(std::time::Instant::now())));
        if unsafe { web.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &done) }.is_ok() {
            WHERE.with(|w| *w.borrow_mut() = page.to_string());
            return;
        }
        PICTURING.with(|p| p.set(None));
    }
    COVER.with(|c| *c.borrow_mut() = None);
    finish_unload(page);
}

unsafe fn read_all(s: &windows::Win32::System::Com::IStream) -> Option<Vec<u8>> {
    use windows::Win32::System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET};
    let mut size = 0u64;
    s.Seek(0, STREAM_SEEK_END, Some(&mut size)).ok()?;
    s.Seek(0, STREAM_SEEK_SET, None).ok()?;
    let mut b = vec![0u8; size as usize];
    let mut got = 0u32;
    s.Read(b.as_mut_ptr() as *mut _, size as u32, Some(&mut got)).ok().ok()?;
    (got as u64 == size && size > 0).then_some(b)
}

fn finish_unload(page: &str) {
    // Used again while the picture was being taken: stays.
    if UNUSED_FOR.with(|u| u.get()) < REST_AFTER {
        COVER.with(|c| *c.borrow_mut() = None);
        return;
    }
    let h = hwnd();
    if COVER.with(|c| c.borrow().is_some()) {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(h), None, true);
        }
    }
    let ctl = UI.with(|u| {
        let mut u = u.borrow_mut();
        u.webview = None;
        u.controller.take()
    });
    if let Some(ctl) = ctl {
        UNLOADED.with(|p| *p.borrow_mut() = Some(page.to_string()));
        unsafe {
            let _ = ctl.Close();
            // What the engine left behind in this process goes back to Windows.
            let _ = windows::Win32::System::Threading::SetProcessWorkingSetSize(windows::Win32::System::Threading::GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}

/// The page the window was showing before the engine was closed (asked once, when the new page is ready).
pub fn page_to_restore() -> Option<String> {
    UNLOADED.with(|p| p.borrow_mut().take())
}

fn wake() {
    if UNUSED_FOR.with(|u| u.replace(0)) >= REST_AFTER {
        let closed = UI.with(|u| u.borrow().controller.is_none()) && UNLOADED.with(|p| p.borrow().is_some());
        if closed {
            let covered = COVER.with(|c| c.borrow().is_some());
            AWAITING.with(|a| a.set(Some(Awaiting { since: std::time::Instant::now(), covered })));
            if !covered {
                cloak(hwnd(), true);
            }
            create_view(hwnd());
        } else {
            set_resting(false);
        }
    }
}

fn set_resting(on: bool) {
    let (web, ctl, h) = UI.with(|u| {
        let u = u.borrow();
        (u.webview.clone(), u.controller.clone(), u.hwnd)
    });
    unsafe {
        if let Some(w) = web.and_then(|w| w.cast::<ICoreWebView2_19>().ok()) {
            let _ = w.SetMemoryUsageTargetLevel(if on { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW } else { COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL });
        }
        if let Some(c) = ctl {
            let _ = c.SetIsVisible(!(on && IsIconic(h).as_bool()));
        }
    }
}

pub fn is_open() -> bool {
    UI.with(|u| !u.borrow().hwnd.is_invalid())
}

pub fn hwnd() -> HWND {
    UI.with(|u| u.borrow().hwnd)
}

pub fn focus() {
    let h = hwnd();
    if !h.is_invalid() {
        let cmd = if unsafe { IsIconic(h) }.as_bool() { SW_RESTORE } else { SW_SHOW };
        crate::sys::show_window(h, cmd);
    }
}

pub fn begin_drag() {
    let h = hwnd();
    if !h.is_invalid() {
        unsafe {
            let _ = ReleaseCapture();
            SendMessageW(h, WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(0)));
        }
    }
}

pub fn minimize() {
    // SW_MINIMIZE activates the next window in the stack; in background mode nothing may change activation.
    let cmd = if crate::sys::background() { SW_SHOWMINNOACTIVE } else { SW_MINIMIZE };
    unsafe {
        let _ = ShowWindow(hwnd(), cmd);
    }
}

pub fn toggle_maximize() {
    // Maximize and restore both activate the window: skipped in background mode.
    if crate::sys::background() {
        return;
    }
    let h = hwnd();
    unsafe {
        let _ = ShowWindow(h, if IsZoomed(h).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
    }
}

thread_local! {
    static RESTORE: std::cell::Cell<Option<RECT>> = const { std::cell::Cell::new(None) };
}

/// Covers the whole monitor (monitor test) and restores the previous size afterwards.
pub fn set_fullscreen(on: bool) {
    let h = hwnd();
    if h.is_invalid() {
        return;
    }
    unsafe {
        if on {
            if RESTORE.with(|r| r.get()).is_some() {
                return;
            }
            let mut wr = RECT::default();
            let _ = GetWindowRect(h, &mut wr);
            RESTORE.with(|r| r.set(Some(wr)));
            let mon = windows::Win32::Graphics::Gdi::MonitorFromWindow(h, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
            let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO { cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32, ..Default::default() };
            if windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi).as_bool() {
                let m = mi.rcMonitor;
                if IsZoomed(h).as_bool() && !crate::sys::background() {
                    let _ = ShowWindow(h, SW_RESTORE);
                }
                let z = if crate::sys::background() { HWND_BOTTOM } else { HWND_TOPMOST };
                let _ = SetWindowPos(h, Some(z), m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED | SWP_NOACTIVATE);
            }
        } else if let Some(r) = RESTORE.with(|r| r.take()) {
            if crate::sys::background() {
                let _ = SetWindowPos(h, Some(HWND_BOTTOM), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOACTIVATE);
            } else {
                let _ = SetWindowPos(h, Some(HWND_NOTOPMOST), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED);
            }
        }
    }
}

pub fn open() {
    if is_open() {
        focus();
        return;
    }
    unsafe {
        let (r, g, b) = BACKGROUND;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: hinstance(),
            lpszClassName: w!("CrosshairGreenDragonWindow"),
            hIcon: app_icon(GetSystemMetrics(SM_CXICON)),
            hIconSm: app_icon(GetSystemMetrics(SM_CXSMICON)),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH(CreateSolidBrush(COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)).0),
            ..Default::default()
        };
        RegisterClassExW(&class);
        let dpi = windows::Win32::UI::HiDpi::GetDpiForSystem() as i32;
        let (w_, h_) = (1280 * dpi / 96, 820 * dpi / 96);
        crate::sys::remember_foreground();
        let Ok(hwnd) = CreateWindowExW(
            // Background test mode: a window Windows never activates, so it cannot take focus from a game.
            if crate::sys::background() { WS_EX_NOACTIVATE } else { WINDOW_EX_STYLE(0) },
            w!("CrosshairGreenDragonWindow"),
            w!("Crosshair Green Dragon"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w_,
            h_,
            None,
            None,
            Some(hinstance()),
            None,
        ) else {
            return;
        };
        UI.with(|u| u.borrow_mut().hwnd = hwnd);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE);
        // Out of sight until the page is drawn: it opens ready, not as a dark window that fills in later.
        cloak(hwnd, true);
        AWAITING.with(|a| a.set(Some(Awaiting { since: std::time::Instant::now(), covered: false })));
        crate::sys::show_window(hwnd, SW_SHOW);
        create_view(hwnd);
    }
}

/// Starts the browser engine inside the window and loads the page.
fn create_view(hwnd: HWND) {
    unsafe {
        let data = std::env::var("LOCALAPPDATA").map(|d| format!(r"{d}\CrosshairGreenDragon\WebView2")).unwrap_or_default();
        let folder = wide(&data);
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env| {
            if result.is_err() || env.is_none() {
                fail();
                return Ok(());
            }
            let env = env.unwrap();
            let env2 = env.clone();
            let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, ctl| {
                if result.is_err() || ctl.is_none() {
                    fail();
                    return Ok(());
                }
                setup(env2.clone(), ctl.unwrap());
                Ok(())
            }));
            let target = hwnd;
            let _ = env.CreateCoreWebView2Controller(target, &handler);
            Ok(())
        }));
        // Test copy only: the automated tests drive the page through a local debugging port. Newer WebView2
        // runtimes ignore WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS, so it is passed through the official option.
        // The normal program never opens a port.
        let options: Option<ICoreWebView2EnvironmentOptions> = match std::env::var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS") {
            Ok(args) if crate::sys::background() && !args.is_empty() => {
                let o = CoreWebView2EnvironmentOptions::default();
                o.set_additional_browser_arguments(args);
                Some(o.into())
            }
            _ => None,
        };
        let result = CreateCoreWebView2EnvironmentWithOptions(windows::core::PCWSTR::null(), windows::core::PCWSTR(folder.as_ptr()), options.as_ref(), &handler);
        if result.is_err() {
            fail();
        }
    }
}

fn fail() {
    close();
    crate::platform::message_box(
        "A interface precisa do Microsoft Edge WebView2 Runtime, que não foi encontrado.\n\nInstale-o pelo site da Microsoft. A mira continua funcionando pela bandeja do sistema.",
    );
}

fn setup(env: ICoreWebView2Environment, ctl: ICoreWebView2Controller) {
    unsafe {
        let Ok(web) = ctl.CoreWebView2() else {
            fail();
            return;
        };
        if let Ok(c2) = ctl.cast::<ICoreWebView2Controller2>() {
            let (r, g, b) = BACKGROUND;
            let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: r, G: g, B: b });
        }
        if let Ok(s) = web.Settings() {
            let dev = std::env::var("CROSSHAIRGREENDRAGON_DEV").is_ok();
            let _ = s.SetAreDefaultContextMenusEnabled(dev);
            let _ = s.SetAreDevToolsEnabled(dev);
            let _ = s.SetIsStatusBarEnabled(false);
            let _ = s.SetIsZoomControlEnabled(false);
            if let Ok(s3) = s.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(dev);
            }
        }

        let _ = web.AddWebResourceRequestedFilter(&HSTRING::from("https://crosshairgreendragon.local/*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL);
        let mut token = 0i64;
        let _ = web.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut uri = PWSTR::null();
                    if let Ok(req) = args.Request() {
                        let _ = req.Uri(&mut uri);
                    }
                    let path = if uri.is_null() { String::new() } else { CoTaskMemPWSTR::from(uri).to_string() };
                    let (body, kind) = if path.ends_with("/logo.png") { (LOGO, "image/png") } else { (PAGE, "text/html; charset=utf-8") };
                    let stream = SHCreateMemStream(Some(body));
                    let header = format!("Content-Type: {kind}");
                    if let Ok(resp) = env.CreateWebResourceResponse(stream.as_ref(), 200, &HSTRING::from("OK"), &HSTRING::from(header)) {
                        let _ = args.SetResponse(&resp);
                    }
                }
                Ok(())
            })),
            &mut token,
        );
        let _ = web.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(move |_, args| {
                if let Some(args) = args {
                    let mut msg = PWSTR::null();
                    if args.WebMessageAsJson(&mut msg).is_ok() {
                        let text = CoTaskMemPWSTR::from(msg).to_string();
                        crate::app::on_ui_message(&text);
                    }
                }
                Ok(())
            })),
            &mut token,
        );

        let _ = ctl.SetIsVisible(true);
        crate::sys::give_back_foreground();
        let hwnd = hwnd();
        UI.with(|u| {
            let mut u = u.borrow_mut();
            u.controller = Some(ctl);
            u.webview = Some(web.clone());
        });
        on_size(hwnd);
        let _ = web.Navigate(&HSTRING::from(HOME));
    }
}

pub fn post(json: String) {
    let web = UI.with(|u| u.borrow().webview.clone());
    if let Some(web) = web {
        unsafe {
            let _ = web.PostWebMessageAsJson(&HSTRING::from(json));
        }
    }
}

/// Destroys the window and the browser engine. Only the native overlay stays alive.
pub fn close() {
    UNUSED_FOR.with(|u| u.set(0));
    UNLOADED.with(|p| *p.borrow_mut() = None);
    AWAITING.with(|a| a.set(None));
    PICTURING.with(|p| p.set(None));
    COVER.with(|c| *c.borrow_mut() = None);
    let (hwnd, ctl) = UI.with(|u| {
        let mut u = u.borrow_mut();
        u.webview = None;
        (std::mem::take(&mut u.hwnd), u.controller.take())
    });
    if let Some(ctl) = ctl {
        unsafe {
            let _ = ctl.Close();
        }
    }
    if !hwnd.is_invalid() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
