//! System helpers shared by the game tools: elevation, PowerShell, downloads with SHA-256,
//! registry, processes and the event bus that carries results from worker threads to the UI thread.
use crate::platform::wide;
use serde_json::Value;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const NO_WINDOW: u32 = 0x0800_0000;

/// Test mode for runs on a PC where someone is playing: `CGD_BACKGROUND=1` opens the window behind everything without
/// taking focus, and keeps the crosshair and game overlay off the screen, so a fullscreen game is never minimized or covered.
pub fn background() -> bool {
    static B: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *B.get_or_init(|| std::env::var("CGD_BACKGROUND").is_ok_and(|v| v == "1"))
}

/// Background mode: the window that was in front when this program started (the game), to hand focus back to.
static PREV_FG: AtomicIsize = AtomicIsize::new(0);

pub fn remember_foreground() {
    if background() && PREV_FG.load(Ordering::SeqCst) == 0 {
        PREV_FG.store(unsafe { GetForegroundWindow() }.0 as isize, Ordering::SeqCst);
    }
}

/// Background mode: if anything in this process took focus (WebView2 can when it is made visible), give it back.
/// Allowed because the foreground process may hand the foreground to another window.
pub fn give_back_foreground() {
    if !background() {
        return;
    }
    unsafe {
        let fg = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let prev = HWND(PREV_FG.load(Ordering::SeqCst) as *mut _);
        if pid == std::process::id() && !prev.is_invalid() && IsWindow(Some(prev)).as_bool() {
            let _ = SetForegroundWindow(prev);
        }
    }
}

/// Windows display scaling of the primary screen (1.0 = 100%, 1.25 = 125%…).
pub fn dpi_scale() -> f32 {
    unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0 }
}

/// Free space, in bytes, on the drive that holds `path` (None if it cannot be read).
pub fn free_bytes(path: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let w = crate::platform::wide(&path.display().to_string());
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None) }.ok().map(|_| free)
}

/// Sends files to the Recycle Bin (recoverable), never a permanent delete.
pub fn recycle(files: &[PathBuf]) -> bool {
    use windows::Win32::UI::Shell::{SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW};
    if files.is_empty() {
        return true;
    }
    // Double-NUL-terminated list of paths.
    let mut list: Vec<u16> = vec![];
    for f in files {
        list.extend(f.display().to_string().encode_utf16());
        list.push(0);
    }
    list.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(list.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 }
}

/// Class of the hidden control window. The test copy uses its own, so a second launch of the real program
/// (which looks the running copy up by this class) can never find the test copy, and the reverse.
pub fn control_class() -> PCWSTR {
    if background() {
        windows::core::w!("CrosshairGreenDragonControlTest")
    } else {
        windows::core::w!("CrosshairGreenDragonControl")
    }
}

/// Extended style for always-on-top overlays: never topmost in background mode, where promoting a window
/// to topmost can make an exclusive-fullscreen game drop out of fullscreen.
pub fn overlay_exstyle() -> WINDOW_EX_STYLE {
    let base = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    if background() { base } else { base | WS_EX_TOPMOST }
}

/// Whether no visible window of another program covers any part of `h`.
fn on_top(h: HWND) -> bool {
    use windows::Win32::Graphics::Gdi::IntersectRect;
    unsafe {
        if GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0 {
            return false;
        }
        let mut us = RECT::default();
        if GetWindowRect(h, &mut us).is_err() {
            return false;
        }
        let mut w = h;
        for _ in 0..200 {
            w = match GetWindow(w, GW_HWNDPREV) {
                Ok(p) if !p.is_invalid() => p,
                _ => return true,
            };
            let (mut r, mut both, mut pid) = (RECT::default(), RECT::default(), 0u32);
            GetWindowThreadProcessId(w, Some(&mut pid));
            if pid != std::process::id() && IsWindowVisible(w).as_bool() && GetWindowRect(w, &mut r).is_ok() && IntersectRect(&mut both, &us, &r).as_bool() {
                return false;
            }
        }
        false
    }
}

/// Places an overlay above everything; in background mode at the bottom instead, never activated.
pub fn raise_overlay(h: HWND) {
    // Already above everything it touches: moving it anyway makes Windows rework the screen under the game each time.
    if !background() && on_top(h) {
        return;
    }
    let z = if background() { HWND_BOTTOM } else { HWND_TOPMOST };
    unsafe {
        let _ = SetWindowPos(h, Some(z), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING);
    }
}

/// Shows a window: normally in front with focus; in background mode at the bottom of the stack, never activated.
pub fn show_window(h: HWND, cmd: SHOW_WINDOW_CMD) {
    unsafe {
        if background() {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(h, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        } else {
            let _ = ShowWindow(h, cmd);
            let _ = SetForegroundWindow(h);
        }
    }
}
pub const WM_BUS: u32 = WM_APP + 4;

// ---------- event bus ----------
static CTL: AtomicIsize = AtomicIsize::new(0);
static QUEUE: Mutex<Vec<Value>> = Mutex::new(Vec::new());

pub fn set_bus_window(h: HWND) {
    CTL.store(h.0 as isize, Ordering::SeqCst);
}

/// Queues an event for the UI thread (any thread may call this).
pub fn emit(v: Value) {
    if let Ok(mut q) = QUEUE.lock() {
        q.push(v);
    }
    let h = CTL.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_BUS, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn drain() -> Vec<Value> {
    QUEUE.lock().map(|mut q| std::mem::take(&mut *q)).unwrap_or_default()
}

// ---------- folders ----------
pub fn local_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("CrosshairGreenDragon")
}

pub fn tools_dir() -> PathBuf {
    let d = local_dir().join("tools");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    let d = PathBuf::from(base).join("CrosshairGreenDragon");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn load_json(name: &str) -> Value {
    std::fs::read_to_string(data_dir().join(name)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

pub fn save_json(name: &str, v: &Value) {
    let path = data_dir().join(name);
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    // Write beside and swap in; if the swap is refused (file briefly locked), write the file directly.
    let swapped = std::fs::write(&tmp, &text).is_ok() && std::fs::rename(&tmp, &path).is_ok();
    if !swapped {
        let _ = std::fs::write(&path, &text);
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------- elevation ----------
pub fn is_elevated() -> bool {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(tok, TokenElevation, Some(&mut e as *mut _ as *mut _), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len).is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

/// Starts a program as administrator (UAC). With `wait`, returns its exit code; without, the process handle stays open in `keep`.
pub fn run_elevated(exe: &str, args: &str, wait: bool) -> Result<(u32, Option<isize>), String> {
    // The UAC prompt switches to the secure desktop, which drops any fullscreen game: never in a test copy.
    if background() {
        return Err("Modo de teste: pedido de administrador bloqueado.".into());
    }
    unsafe {
        let verb = wide("runas");
        let file = wide(exe);
        let params = wide(args);
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if ShellExecuteExW(&mut info).is_err() {
            return Err("A permissão de administrador foi negada ou cancelada.".into());
        }
        if !wait {
            return Ok((0, Some(info.hProcess.0 as isize)));
        }
        let _ = WaitForSingleObject(info.hProcess, 120_000);
        let mut code = 1u32;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        Ok((code, None))
    }
}

pub fn process_alive(h: isize) -> bool {
    unsafe { WaitForSingleObject(HANDLE(h as *mut _), 0) == WAIT_TIMEOUT }
}

// ---------- child processes die with this program ----------
static JOB: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

/// Ties a child process to this program: if the program closes for any reason (crash, killed), Windows closes the child too.
pub fn adopt(child: &std::process::Child) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::JobObjects::*;
    let job = *JOB.get_or_init(|| unsafe {
        let Ok(h) = CreateJobObjectW(None, PCWSTR::null()) else { return 0 };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(h, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
        h.0 as isize
    });
    if job != 0 {
        unsafe {
            let _ = AssignProcessToJobObject(HANDLE(job as *mut _), HANDLE(child.as_raw_handle()));
        }
    }
}

// ---------- PowerShell ----------
fn encode_ps(script: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Runs a PowerShell script hidden and returns (success, stdout). The script is passed encoded, never concatenated into a shell line.
pub fn run_ps(script: &str, env: &[(&str, &str)]) -> (bool, String) {
    let full = format!("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8\n{script}");
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encode_ps(&full)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(NO_WINDOW);
    for (k, v) in env {
        c.env(k, v);
    }
    match c.output() {
        Ok(o) => (o.status.success(), String::from_utf8_lossy(&o.stdout).trim().to_string()),
        Err(e) => (false, e.to_string()),
    }
}

/// A PowerShell process kept running, for streamed output.
pub fn spawn_ps(script: &str, args_env: &[(&str, &str)]) -> std::io::Result<std::process::Child> {
    let full = format!("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8\n{script}");
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encode_ps(&full)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(NO_WINDOW);
    for (k, v) in args_env {
        c.env(k, v);
    }
    c.spawn()
}

// ---------- shell ----------
pub fn shell_open(target: &str, dir: Option<&str>) -> bool {
    // A test copy never opens other programs or folders: they would come to the front over a game.
    if background() {
        return true;
    }
    unsafe {
        let t = wide(target);
        let d = dir.map(wide);
        let r = ShellExecuteW(None, windows::core::w!("open"), PCWSTR(t.as_ptr()), PCWSTR::null(), d.as_ref().map(|d| PCWSTR(d.as_ptr())).unwrap_or(PCWSTR::null()), SW_SHOWNORMAL);
        r.0 as isize > 32
    }
}

/// Opens the file's folder with the file selected (through the shell, so paths with spaces work).
pub fn show_in_folder(file: &str) {
    if background() {
        return;
    }
    unsafe {
        let w = wide(file);
        let pidl = ILCreateFromPathW(PCWSTR(w.as_ptr()));
        if pidl.is_null() {
            return;
        }
        let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
        ILFree(Some(pidl));
    }
}

// ---------- processes ----------
pub struct Proc {
    pub pid: u32,
    pub exe: String,
}

pub fn processes() -> Vec<Proc> {
    let mut out = vec![];
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let end = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                out.push(Proc { pid: e.th32ProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..end]) });
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

pub fn pid_alive(pid: u32) -> bool {
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => {
                let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                alive
            }
            Err(_) => false,
        }
    }
}

// ---------- registry (current user unless stated) ----------
pub fn reg_root(name: &str) -> HKEY {
    if name.eq_ignore_ascii_case("HKLM") {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    }
}

pub fn reg_get_string(root: HKEY, path: &str, name: &str) -> Option<String> {
    unsafe {
        let (p, n) = (wide(path), wide(name));
        let mut size = 0u32;
        if RegGetValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_SZ, None, None, Some(&mut size)).is_err() {
            return None;
        }
        let mut buf = vec![0u16; (size as usize / 2) + 1];
        if RegGetValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).is_err() {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

pub fn reg_get_dword(root: HKEY, path: &str, name: &str) -> Option<u32> {
    unsafe {
        let (p, n) = (wide(path), wide(name));
        let mut v = 0u32;
        let mut size = 4u32;
        RegGetValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as *mut _), Some(&mut size)).ok().ok()?;
        Some(v)
    }
}

pub fn reg_get_binary(root: HKEY, path: &str, name: &str) -> Option<Vec<u8>> {
    unsafe {
        let (p, n) = (wide(path), wide(name));
        let mut size = 0u32;
        RegGetValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_BINARY, None, None, Some(&mut size)).ok().ok()?;
        let mut buf = vec![0u8; size as usize];
        RegGetValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)).ok().ok()?;
        buf.truncate(size as usize);
        Some(buf)
    }
}

fn reg_set(root: HKEY, path: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) -> bool {
    unsafe {
        let (p, n) = (wide(path), wide(name));
        RegSetKeyValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()), kind.0, Some(data.as_ptr() as *const _), data.len() as u32).is_ok()
    }
}

pub fn reg_set_string(root: HKEY, path: &str, name: &str, value: &str) -> bool {
    let w = wide(value);
    let bytes: Vec<u8> = w.iter().flat_map(|u| u.to_le_bytes()).collect();
    reg_set(root, path, name, REG_SZ, &bytes)
}

pub fn reg_set_dword(root: HKEY, path: &str, name: &str, value: u32) -> bool {
    reg_set(root, path, name, REG_DWORD, &value.to_le_bytes())
}

pub fn reg_set_binary(root: HKEY, path: &str, name: &str, value: &[u8]) -> bool {
    reg_set(root, path, name, REG_BINARY, value)
}

pub fn reg_delete(root: HKEY, path: &str, name: &str) -> bool {
    unsafe {
        let (p, n) = (wide(path), wide(name));
        let r = RegDeleteKeyValueW(root, PCWSTR(p.as_ptr()), PCWSTR(n.as_ptr()));
        r.is_ok() || r == ERROR_FILE_NOT_FOUND
    }
}

// ---------- downloads (WinHTTP) with SHA-256 ----------
pub fn download(url: &str, dest: &Path, mut progress: impl FnMut(u64, u64)) -> Result<String, String> {
    use windows::Win32::Networking::WinHttp::*;
    unsafe {
        let session = WinHttpOpen(windows::core::w!("CrosshairGreenDragon"), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if session.is_null() {
            return Err("Sem acesso à internet.".into());
        }
        let close = |h: *mut core::ffi::c_void| {
            let _ = WinHttpCloseHandle(h);
        };
        let result = (|| -> Result<String, String> {
            let mut current = url.to_string();
            for _ in 0..8 {
                let w = wide(&current);
                let mut host = [0u16; 256];
                let mut path = [0u16; 4096];
                let mut comps = URL_COMPONENTS {
                    dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
                    lpszHostName: PWSTR(host.as_mut_ptr()),
                    dwHostNameLength: host.len() as u32,
                    lpszUrlPath: PWSTR(path.as_mut_ptr()),
                    dwUrlPathLength: path.len() as u32,
                    ..Default::default()
                };
                WinHttpCrackUrl(&w[..w.len() - 1], 0, &mut comps).map_err(|e| e.to_string())?;
                let conn = WinHttpConnect(session, PCWSTR(host.as_ptr()), comps.nPort, 0);
                if conn.is_null() {
                    return Err("Não foi possível conectar.".into());
                }
                let req = WinHttpOpenRequest(conn, windows::core::w!("GET"), PCWSTR(path.as_ptr()), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE);
                if req.is_null() {
                    close(conn);
                    return Err("Não foi possível abrir a requisição.".into());
                }
                // Follow redirects ourselves so a GitHub release link keeps working across hosts.
                let policy: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
                let _ = WinHttpSetOption(Some(req), WINHTTP_OPTION_REDIRECT_POLICY, Some(&policy.to_le_bytes()));
                if WinHttpSendRequest(req, None, None, 0, 0, 0).is_err() || WinHttpReceiveResponse(req, std::ptr::null_mut()).is_err() {
                    close(req);
                    close(conn);
                    return Err("Falha de rede ao baixar.".into());
                }
                let mut status = 0u32;
                let mut len = 4u32;
                let _ = WinHttpQueryHeaders(req, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut _ as *mut _), &mut len, std::ptr::null_mut());
                if (300..400).contains(&status) {
                    let mut buf = vec![0u16; 4096];
                    let mut blen = (buf.len() * 2) as u32;
                    let ok = WinHttpQueryHeaders(req, WINHTTP_QUERY_LOCATION, PCWSTR::null(), Some(buf.as_mut_ptr() as *mut _), &mut blen, std::ptr::null_mut()).is_ok();
                    close(req);
                    close(conn);
                    if !ok {
                        return Err("Redirecionamento sem destino.".into());
                    }
                    current = String::from_utf16_lossy(&buf[..(blen / 2) as usize]);
                    continue;
                }
                if status != 200 {
                    close(req);
                    close(conn);
                    return Err(format!("Download falhou (HTTP {status})."));
                }
                let mut total = 0u64;
                {
                    let mut buf = vec![0u16; 64];
                    let mut blen = (buf.len() * 2) as u32;
                    if WinHttpQueryHeaders(req, WINHTTP_QUERY_CONTENT_LENGTH, PCWSTR::null(), Some(buf.as_mut_ptr() as *mut _), &mut blen, std::ptr::null_mut()).is_ok() {
                        total = String::from_utf16_lossy(&buf[..(blen / 2) as usize]).trim().parse().unwrap_or(0);
                    }
                }
                let part = dest.with_extension("part");
                let mut file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
                let mut hasher = Sha256::new();
                let mut done = 0u64;
                let mut chunk = vec![0u8; 256 * 1024];
                let mut last = std::time::Instant::now();
                loop {
                    let mut read = 0u32;
                    if WinHttpReadData(req, chunk.as_mut_ptr() as *mut _, chunk.len() as u32, &mut read).is_err() {
                        close(req);
                        close(conn);
                        return Err("A conexão caiu durante o download.".into());
                    }
                    if read == 0 {
                        break;
                    }
                    let slice = &chunk[..read as usize];
                    std::io::Write::write_all(&mut file, slice).map_err(|e| e.to_string())?;
                    hasher.update(slice);
                    done += read as u64;
                    if last.elapsed().as_millis() > 250 {
                        last = std::time::Instant::now();
                        progress(done, total);
                    }
                }
                drop(file);
                close(req);
                close(conn);
                progress(done, total);
                let _ = std::fs::remove_file(dest);
                std::fs::rename(&part, dest).map_err(|e| e.to_string())?;
                return Ok(hasher.finish_hex());
            }
            Err("Redirecionamentos demais.".into())
        })();
        close(session);
        result
    }
}

/// Small text download (checksum lists).
pub fn download_text(url: &str) -> Result<String, String> {
    // One file per call: the update check and the FFmpeg install can run at the same time.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = std::env::temp_dir().join(format!("cgd-{}-{}.txt", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    download(url, &tmp, |_, _| {})?;
    let t = std::fs::read_to_string(&tmp).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&tmp);
    t
}

/// SHA-256 through Windows CNG.
pub struct Sha256 {
    h: windows::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE,
}

impl Sha256 {
    pub fn new() -> Self {
        use windows::Win32::Security::Cryptography::*;
        let mut h = BCRYPT_HASH_HANDLE::default();
        unsafe {
            let _ = BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut h, None, None, 0);
        }
        Sha256 { h }
    }
    pub fn update(&mut self, data: &[u8]) {
        unsafe {
            let _ = windows::Win32::Security::Cryptography::BCryptHashData(self.h, data, 0);
        }
    }
    pub fn finish_hex(self) -> String {
        let mut out = [0u8; 32];
        unsafe {
            let _ = windows::Win32::Security::Cryptography::BCryptFinishHash(self.h, &mut out, 0);
            let _ = windows::Win32::Security::Cryptography::BCryptDestroyHash(self.h);
        }
        out.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Valid Authenticode signature from the expected publisher.
pub fn signed_by(file: &Path, publisher: &str) -> bool {
    let (ok, out) = run_ps(
        "$s=Get-AuthenticodeSignature -LiteralPath $env:CGD_FILE; '' + $s.Status + '|' + $s.SignerCertificate.Subject",
        &[("CGD_FILE", &file.display().to_string())],
    );
    let mut it = out.splitn(2, '|');
    ok && it.next() == Some("Valid") && it.next().is_some_and(|s| s.to_lowercase().contains(&publisher.to_lowercase()))
}

pub fn expand_zip(zip: &Path, dest: &Path) -> bool {
    let (ok, _) = run_ps(
        "$ErrorActionPreference='Stop'; Remove-Item -LiteralPath $env:CGD_DST -Recurse -Force -EA SilentlyContinue; Expand-Archive -LiteralPath $env:CGD_ZIP -DestinationPath $env:CGD_DST -Force",
        &[("CGD_ZIP", &zip.display().to_string()), ("CGD_DST", &dest.display().to_string())],
    );
    ok && dest.is_dir()
}

pub fn timestamp() -> String {
    unsafe {
        let t = windows::Win32::System::SystemInformation::GetLocalTime();
        format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
    }
}

/// Short confirmation sounds for actions taken by shortcut while the game is in front and the window is closed.
#[derive(Clone, Copy)]
pub enum Chime {
    Saved,
    RecStart,
    RecStop,
    Failed,
}

/// A mono 16-bit WAV of plain tones, each (frequency Hz, milliseconds); 0 Hz is a pause.
fn tones_wav(tones: &[(f32, u32)]) -> Vec<u8> {
    const RATE: u32 = 44_100;
    let mut pcm: Vec<i16> = vec![];
    for &(hz, ms) in tones {
        let n = RATE * ms / 1000;
        for i in 0..n {
            let t = i as f32 / RATE as f32;
            // Soft attack and release, so the tone does not click.
            let env = (i as f32 / 220.0).min(1.0) * ((n - i) as f32 / 660.0).min(1.0);
            let v = if hz > 0.0 { (t * hz * std::f32::consts::TAU).sin() * env * 0.32 } else { 0.0 };
            pcm.push((v * i16::MAX as f32) as i16);
        }
    }
    let data_len = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        w.extend_from_slice(&s.to_le_bytes());
    }
    w
}

pub fn chime(kind: Chime) {
    use std::sync::OnceLock;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static SOUNDS: OnceLock<[Vec<u8>; 4]> = OnceLock::new();
    let s = SOUNDS.get_or_init(|| {
        [
            tones_wav(&[(880.0, 70), (0.0, 25), (1320.0, 110)]),
            tones_wav(&[(660.0, 90), (0.0, 30), (660.0, 90)]),
            tones_wav(&[(990.0, 80), (0.0, 25), (660.0, 120)]),
            tones_wav(&[(220.0, 260)]),
        ]
    });
    let wav = &s[kind as usize];
    // The bytes live in a static, so the asynchronous player can keep reading them after this returns.
    unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Picks a folder with the system dialog.
pub fn pick_folder(owner: HWND, start: &str) -> Option<String> {
    use windows::Win32::System::Com::*;
    if background() {
        return None;
    }
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = dlg.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        let s = wide(start);
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(s.as_ptr()), None) {
            let _ = dlg.SetFolder(&item);
        }
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Parses an accelerator like "Control+Shift+O" into (modifiers, virtual key) for RegisterHotKey.
pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    // "Alt++" (the plus key itself) would split into an empty part.
    let s = if s.ends_with("++") { format!("{}Plus", &s[..s.len() - 1]) } else { s.to_string() };
    let mut mods = 0u32;
    let mut vk = 0u32;
    for part in s.split('+').map(str::trim) {
        let lower = part.to_lowercase();
        let named = match lower.as_str() {
            "control" | "ctrl" => {
                mods |= 0x0002;
                continue;
            }
            "alt" => {
                mods |= 0x0001;
                continue;
            }
            "shift" => {
                mods |= 0x0004;
                continue;
            }
            "backspace" => 0x08,
            "tab" => 0x09,
            "enter" | "return" => 0x0D,
            "pause" => 0x13,
            "capslock" => 0x14,
            "space" | "spacebar" => 0x20,
            "pageup" => 0x21,
            "pagedown" => 0x22,
            "end" => 0x23,
            "home" => 0x24,
            "arrowleft" | "left" => 0x25,
            "arrowup" | "up" => 0x26,
            "arrowright" | "right" => 0x27,
            "arrowdown" | "down" => 0x28,
            "printscreen" => 0x2C,
            "insert" => 0x2D,
            "delete" => 0x2E,
            "contextmenu" => 0x5D,
            "numpadmultiply" => 0x6A,
            "numpadadd" => 0x6B,
            "numpadsubtract" => 0x6D,
            "numpaddecimal" => 0x6E,
            "numpaddivide" => 0x6F,
            "scrolllock" => 0x91,
            "plus" => 0xBB,
            _ => 0,
        };
        if named != 0 {
            vk = named;
            continue;
        }
        // "VK186": any virtual key by number (keys without a portable name, from the raw-input recorder).
        if let Some(n) = lower.strip_prefix("vk").and_then(|d| d.parse::<u32>().ok()).filter(|n| (8..=254).contains(n)) {
            vk = n;
            continue;
        }
        if let Some(n) = lower.strip_prefix("numpad").and_then(|d| d.parse::<u32>().ok()).filter(|n| *n <= 9) {
            vk = 0x60 + n;
            continue;
        }
        if lower.len() > 1 && lower.starts_with('f') && lower[1..].parse::<u32>().is_ok() {
            let n: u32 = lower[1..].parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            vk = 0x6F + n;
            continue;
        }
        let mut chars = part.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else { return None };
        if c.is_ascii_alphanumeric() {
            vk = c.to_ascii_uppercase() as u32;
            continue;
        }
        if c == ' ' {
            vk = 0x20;
            continue;
        }
        // Any other single character (symbols, ç, ´ ...): the key that types it on the current layout.
        let mut buf = [0u16; 2];
        let code = c.encode_utf16(&mut buf);
        if code.len() != 1 {
            return None;
        }
        let r = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(code[0]) };
        if r == -1 || (r & 0xFF) == 0xFF {
            return None;
        }
        vk = (r & 0xFF) as u32;
    }
    // A single key without modifiers is allowed: hotkeys are read from raw input, not reserved with RegisterHotKey.
    (vk != 0).then_some((mods | 0x4000, vk))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys_parse() {
        assert_eq!(parse_hotkey("Control+Shift+O"), Some((0x0002 | 0x0004 | 0x4000, 'O' as u32)));
        assert_eq!(parse_hotkey("Alt+Home"), Some((0x0001 | 0x4000, 0x24)));
        assert_eq!(parse_hotkey("Alt+F9"), Some((0x0001 | 0x4000, 0x78)));
        assert_eq!(parse_hotkey("O"), Some((0x4000, 'O' as u32)));
        assert_eq!(parse_hotkey("Alt+V"), Some((0x0001 | 0x4000, 'V' as u32)));
        assert_eq!(parse_hotkey("Control+VK186"), Some((0x0002 | 0x4000, 186)));
        assert_eq!(parse_hotkey("Alt+PageDown"), Some((0x0001 | 0x4000, 0x22)));
        assert_eq!(parse_hotkey("Control+Insert"), Some((0x0002 | 0x4000, 0x2D)));
        assert_eq!(parse_hotkey("Alt+ArrowUp"), Some((0x0001 | 0x4000, 0x26)));
        assert_eq!(parse_hotkey("Alt+Numpad5"), Some((0x0001 | 0x4000, 0x65)));
        assert_eq!(parse_hotkey("Alt++"), Some((0x0001 | 0x4000, 0xBB)));
        assert!(parse_hotkey("Alt+;").is_some());
        assert!(parse_hotkey("Control+Shift+!").is_some());
        assert_eq!(parse_hotkey("Control+Nada"), None);
    }

    #[test]
    fn sha256_matches_known_vector() {
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(h.finish_hex(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
