//! Thin wrappers over Win32: overlay window, monitors, foreground process, autostart, cursors, dialogs.
use std::ffi::c_void;
use tiny_skia::Pixmap;
use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn hinstance() -> HINSTANCE {
    unsafe { GetModuleHandleW(None).map(|h| HINSTANCE(h.0)).unwrap_or_default() }
}

/// Loads the embedded icon at an exact size, so small icons are not stretched from the default frame.
pub fn app_icon(size: i32) -> HICON {
    unsafe {
        LoadImageW(Some(hinstance()), PCWSTR(1 as *const u16), IMAGE_ICON, size, size, LR_DEFAULTCOLOR | LR_SHARED)
            .map(|h| HICON(h.0))
            .unwrap_or_default()
    }
}

unsafe extern "system" fn overlay_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(h, m, w, l)
}

/// Click-through, always-on-top, per-pixel-alpha window updated only when its content changes.
pub struct Overlay {
    pub hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    size: (u32, u32),
    visible: bool,
}

impl Overlay {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let class = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: hinstance(), lpszClassName: w!("CrosshairGreenDragonOverlay"), ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                crate::sys::overlay_exstyle(),
                w!("CrosshairGreenDragonOverlay"),
                w!("Crosshair Green Dragon Overlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                None,
                None,
                Some(hinstance()),
                None,
            )?;
            Ok(Self { hwnd, dc: CreateCompatibleDC(None), bitmap: HBITMAP::default(), old: HGDIOBJ::default(), bits: std::ptr::null_mut(), size: (0, 0), visible: false })
        }
    }

    fn ensure(&mut self, w: u32, h: u32) -> bool {
        if self.size == (w, h) && !self.bits.is_null() {
            return true;
        }
        unsafe {
            if !self.bitmap.is_invalid() {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            match CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) if !bits.is_null() => {
                    self.bitmap = b;
                    self.old = SelectObject(self.dc, b.into());
                    self.bits = bits as *mut u8;
                    self.size = (w, h);
                    true
                }
                _ => {
                    self.bitmap = HBITMAP::default();
                    self.bits = std::ptr::null_mut();
                    self.size = (0, 0);
                    false
                }
            }
        }
    }

    pub fn present(&mut self, pm: &Pixmap, x: i32, y: i32) {
        let (w, h) = (pm.width(), pm.height());
        if !self.ensure(w, h) {
            return;
        }
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.bits, (w * h * 4) as usize);
            for (d, s) in dst.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = s[3];
            }
            let pos = POINT { x, y };
            let size = SIZE { cx: w as i32, cy: h as i32 };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&pos), Some(&size), Some(self.dc), Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
            if !self.visible {
                // Background test mode counts it as shown but keeps it off the screen.
                if !crate::sys::background() {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                self.visible = true;
                self.top();
            }
        }
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Excludes the overlay from captures that honor display affinity (screenshots, recordings, screen sharing).
    /// Off by default: NVIDIA ShadowPlay's DESKTOP capture refuses to record while such a window exists
    /// ("A protected app is preventing desktop capture"); with desktop capture off in the NVIDIA app, it records
    /// only the game and keeps working. Requires Windows 10 2004 or later.
    pub fn set_hidden_from_capture(&self, hidden: bool) -> bool {
        let mode = if hidden { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        unsafe { SetWindowDisplayAffinity(self.hwnd, mode).is_ok() }
    }

    /// Other topmost windows can cover the overlay, so its Z position is reasserted periodically.
    pub fn top(&self) {
        if self.visible {
            crate::sys::raise_overlay(self.hwnd);
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Display {
    pub id: String,
    pub label: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub dpi: u32,
    pub primary: bool,
}

unsafe extern "system" fn monitor_cb(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
    let list = &mut *(data.0 as *mut Vec<Display>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(m, &mut info as *mut _ as *mut MONITORINFO).as_bool() {
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let end = info.szDevice.iter().position(|c| *c == 0).unwrap_or(info.szDevice.len());
        let id = String::from_utf16_lossy(&info.szDevice[..end]);
        let r = info.monitorInfo.rcMonitor;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        list.push(Display { label: format!("{} ({w}×{h})", id.trim_start_matches(r"\\.\")), id, x: r.left, y: r.top, w, h, dpi: dx, primary: info.monitorInfo.dwFlags & 1 != 0 });
    }
    BOOL(1)
}

pub fn displays() -> Vec<Display> {
    let mut list: Vec<Display> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(monitor_cb), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

#[derive(Clone, Debug, Default)]
pub struct Foreground {
    pub exe: String,
    pub covers_monitor: bool,
    /// It fills the primary monitor, the one the clips record.
    pub on_primary: bool,
    pub hwnd: isize,
}

pub fn foreground() -> Foreground {
    unsafe {
        let h = GetForegroundWindow();
        if h.is_invalid() {
            return Foreground::default();
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut exe = String::new();
        if let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            if QueryFullProcessImageNameW(p, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut n).is_ok() {
                exe = String::from_utf16_lossy(&buf[..n as usize]);
            }
            let _ = CloseHandle(p);
        }
        let mut class = [0u16; 64];
        let c = GetClassNameW(h, &mut class);
        let class = String::from_utf16_lossy(&class[..c.max(0) as usize]);
        let mut rect = RECT::default();
        let _ = GetWindowRect(h, &mut rect);
        let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut covers = false;
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let m = mi.rcMonitor;
            covers = rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom && class != "WorkerW" && class != "Progman";
        }
        Foreground { exe, covers_monitor: covers, on_primary: covers && mi.dwFlags & 1 != 0, hwnd: h.0 as isize }
    }
}

/// True for executables that are never games: Windows components.
pub fn is_system_exe(exe: &str) -> bool {
    let e = exe.to_ascii_lowercase();
    e.is_empty() || e.starts_with(r"c:\windows\") || e.contains(r"\windowsapps\microsoft.")
}

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

pub fn set_autostart(on: bool) {
    // A test copy must never point the user's Windows startup at itself (the Run key is shared by every copy).
    if crate::sys::background() {
        return;
    }
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).is_ok() {
            if on {
                if let Ok(exe) = std::env::current_exe() {
                    let cmd = wide(&format!("\"{}\" --tray", exe.display()));
                    let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
                    let _ = RegSetValueExW(key, w!("CrosshairGreenDragon"), None, REG_SZ, Some(bytes));
                }
            } else {
                let _ = RegDeleteValueW(key, w!("CrosshairGreenDragon"));
            }
            let _ = RegCloseKey(key);
        }
    }
}

/// Removes the startup entry written under the previous program name.
pub fn remove_old_autostart() {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).is_ok() {
            let _ = RegDeleteValueW(key, w!("DragonSight"));
            let _ = RegCloseKey(key);
        }
    }
}

/// Builds a Windows cursor from a premultiplied image. The caller owns the handle.
pub fn make_cursor(pm: &Pixmap, hot_x: u32, hot_y: u32) -> Option<HICON> {
    unsafe {
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (d, s) in dst.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
        let mask = CreateBitmap(w, h, 1, 1, None);
        let ii = ICONINFO { fIcon: FALSE, xHotspot: hot_x, yHotspot: hot_y, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

pub fn apply_system_cursor(icon: HICON, types: &[u32]) {
    unsafe {
        for t in types {
            if let Ok(copy) = CopyIcon(icon) {
                let _ = SetSystemCursor(HCURSOR(copy.0), SYSTEM_CURSOR_ID(*t));
            }
        }
        let _ = DestroyIcon(icon);
    }
}

pub fn reset_system_cursors() {
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETCURSORS, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
    }
}

pub fn pick_exe(owner: HWND) -> Option<String> {
    // Dialogs come to the front: never in a test copy.
    if crate::sys::background() {
        return None;
    }
    unsafe {
        let mut buf = [0u16; 1024];
        let filter = wide("Programas (*.exe)\0*.exe\0");
        let mut ofn = OPENFILENAMEW {
            lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: owner,
            lpstrFilter: PCWSTR(filter.as_ptr()),
            lpstrFile: PWSTR(buf.as_mut_ptr()),
            nMaxFile: buf.len() as u32,
            Flags: OFN_FILEMUSTEXIST | OFN_NOCHANGEDIR,
            ..Default::default()
        };
        if GetOpenFileNameW(&mut ofn).as_bool() {
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        } else {
            None
        }
    }
}

pub fn message_box(text: &str) {
    if crate::sys::background() {
        return;
    }
    unsafe {
        MessageBoxW(None, &HSTRING::from(text), w!("Crosshair Green Dragon"), MB_OK | MB_ICONINFORMATION);
    }
}

/// Lists the Steam library roots from the registry and libraryfolders.vdf.
pub fn steam_cs2_cfg_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let steam = unsafe {
        let mut buf = [0u16; 520];
        let mut len = (buf.len() * 2) as u32;
        RegGetValueW(HKEY_CURRENT_USER, w!(r"Software\Valve\Steam"), w!("SteamPath"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut len))
            .ok()
            .ok()?;
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        PathBuf::from(String::from_utf16_lossy(&buf[..end]))
    };
    let mut roots = vec![steam.clone()];
    if let Ok(vdf) = std::fs::read_to_string(steam.join(r"steamapps\libraryfolders.vdf")) {
        for line in vdf.lines() {
            let mut parts = line.trim().split('"').filter(|s| !s.trim().is_empty());
            if parts.next() == Some("path") {
                if let Some(p) = parts.next() {
                    roots.push(PathBuf::from(p.replace(r"\\", r"\")));
                }
            }
        }
    }
    roots.into_iter().map(|r| r.join(r"steamapps\common\Counter-Strike Global Offensive\game\csgo\cfg")).find(|p| p.is_dir())
}
