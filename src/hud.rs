//! "Overlay de jogo": FPS, frame time, 1% low, CPU/GPU/RAM usage, temperatures and clocks drawn over the game.
//! Nothing is injected into the game and its memory is never read: the overlay is a separate click-through window.
//! FPS comes from the frame-presentation events Windows publishes (ETW), read by Intel's PresentMon (MIT);
//! temperatures from LibreHardwareMonitor (MPL-2.0). Both are downloaded on demand and verified
//! (Intel signature / pinned SHA-256). They need administrator rights, so they run in a helper started once
//! per session ("--hud-host"); this process only reads the helper's results and draws.
use crate::platform::hinstance;
use crate::sys::{self, emit};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::BufRead;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub const PM_VERSION: &str = "2.6.0";
const PM_SESSION: &str = "CrosshairGreenDragonFPS";
const LHM_VERSION: &str = "0.9.6";
const LHM_URL: &str = "https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/releases/download/v0.9.6/LibreHardwareMonitor.zip";
const LHM_SHA256: &str = "086d9f1b5a99e643edc2cfaaac16051685b551e4c5ac0b32a57c58c0e529c001";
const SENSOR_PS: &str = include_str!("sensor-stream.ps1");
const FILE: &str = "overlay.json";
const IGNORE: [&str; 13] = [
    "dwm.exe", "explorer.exe", "searchhost.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe", "textinputhost.exe", "crosshair green dragon.exe",
    "crosshair-green-dragon.exe", "applicationframehost.exe", "systemsettings.exe", "lockapp.exe", "widgets.exe", "msedgewebview2.exe",
];

pub const ITEMS: [&str; 12] = ["fps", "frametime", "low1", "cpuLoad", "cpuTemp", "cpuClock", "gpuLoad", "gpuTemp", "gpuClock", "ram", "vram", "game"];

// ---------- settings ----------
/// The settings are read from disk once and kept here; the overlay asks for them every second.
static CONFIG: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);

pub fn config() -> Value {
    if let Some(c) = CONFIG.lock().ok().and_then(|g| g.clone()) {
        return c;
    }
    let c = load_config();
    if let Ok(mut g) = CONFIG.lock() {
        *g = Some(c.clone());
    }
    c
}

fn load_config() -> Value {
    let mut c = json!({"corner":"top-right","hotkey":"Control+Shift+O","opacity":0.74,"size":"md","layout":"vertical","onlyInGame":false,
        "items":{"fps":true,"frametime":true,"low1":true,"cpuLoad":true,"cpuTemp":true,"cpuClock":false,"gpuLoad":true,"gpuTemp":true,"gpuClock":false,"ram":true,"vram":false,"game":true}});
    if let Some(o) = sys::load_json(FILE).as_object() {
        for (k, v) in o {
            if k == "items" {
                if let Some(items) = v.as_object() {
                    for (i, b) in items {
                        if ITEMS.contains(&i.as_str()) {
                            c["items"][i] = json!(b.as_bool().unwrap_or(false));
                        }
                    }
                }
            } else {
                c[k] = v.clone();
            }
        }
    }
    c
}

/// Applies a patch. The hotkey is validated by the caller (registration may fail).
pub fn set_config(p: &Value) -> Value {
    let mut c = config();
    if let Some(v) = p["corner"].as_str().filter(|v| ["top-left", "top-right", "bottom-left", "bottom-right"].contains(v)) {
        c["corner"] = json!(v);
    }
    if let Some(v) = p["opacity"].as_f64() {
        c["opacity"] = json!(v.clamp(0.15, 1.0));
    }
    if let Some(v) = p["size"].as_str().filter(|v| ["sm", "md", "lg"].contains(v)) {
        c["size"] = json!(v);
    }
    if let Some(v) = p["layout"].as_str().filter(|v| ["vertical", "horizontal"].contains(v)) {
        c["layout"] = json!(v);
    }
    if let Some(items) = p["items"].as_object() {
        for (k, v) in items {
            if ITEMS.contains(&k.as_str()) {
                c["items"][k] = json!(v.as_bool().unwrap_or(false));
            }
        }
    }
    if let Some(h) = p["hotkey"].as_str().filter(|h| sys::parse_hotkey(h).is_some()) {
        c["hotkey"] = json!(h);
    }
    if let Some(b) = p["onlyInGame"].as_bool() {
        c["onlyInGame"] = json!(b);
    }
    sys::save_json(FILE, &c);
    if let Ok(mut g) = CONFIG.lock() {
        *g = Some(c.clone());
    }
    c
}

// ---------- components ----------
fn pm_path() -> PathBuf {
    sys::tools_dir().join(format!("PresentMon-{PM_VERSION}.exe"))
}
fn lhm_dir() -> PathBuf {
    sys::tools_dir().join(format!("lhm-{LHM_VERSION}"))
}
fn lhm_dll() -> PathBuf {
    lhm_dir().join("LibreHardwareMonitorLib.dll")
}
fn host_dir() -> PathBuf {
    let d = sys::local_dir().join("hud");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn fps_ready() -> bool {
    pm_path().exists()
}
pub fn sensors_ready() -> bool {
    lhm_dll().exists()
}

/// Downloads PresentMon (accepted only with a valid Intel signature) and LibreHardwareMonitor (pinned SHA-256).
pub fn ensure_components() -> Result<(), String> {
    let pm = pm_path();
    if pm.exists() && !sys::signed_by(&pm, "Intel Corporation") {
        let _ = std::fs::remove_file(&pm);
    }
    if !pm.exists() {
        emit(json!({"ev":"hudProgress","stage":"presentmon"}));
        let url = format!("https://github.com/GameTechDev/PresentMon/releases/download/v{PM_VERSION}/PresentMon-{PM_VERSION}-x64.exe");
        sys::download(&url, &pm, |_, _| {})?;
        if !sys::signed_by(&pm, "Intel Corporation") {
            let _ = std::fs::remove_file(&pm);
            return Err("A assinatura do PresentMon baixado não confere. Arquivo descartado.".into());
        }
    }
    if !lhm_dll().exists() {
        emit(json!({"ev":"hudProgress","stage":"sensors"}));
        let zip = sys::tools_dir().join("lhm.zip");
        let got = sys::download(LHM_URL, &zip, |_, _| {})?;
        if got != LHM_SHA256 {
            let _ = std::fs::remove_file(&zip);
            return Err("O pacote de sensores baixado não confere com a soma SHA-256 esperada. Descartado.".into());
        }
        let ok = sys::expand_zip(&zip, &lhm_dir());
        let _ = std::fs::remove_file(&zip);
        if !ok || !lhm_dll().exists() {
            return Err("Não foi possível extrair o pacote de sensores.".into());
        }
    }
    Ok(())
}

// ---------- the elevated helper ("--hud-host <parent pid>") ----------
struct Frames {
    by_pid: HashMap<u32, (String, Vec<(Instant, f64)>)>,
}

/// FPS of the game in front. Nothing else is measured: when the window in front is not a game, there is no reading.
fn compute(fr: &mut Frames, fg_pid: u32, fg_is_game: bool) -> Value {
    let now = Instant::now();
    let recent = |v: &Vec<(Instant, f64)>, ms: u128| v.last().is_some_and(|l| now.duration_since(l.0).as_millis() < ms);
    let best = (fg_is_game && fr.by_pid.get(&fg_pid).is_some_and(|(_, v)| recent(v, 1500))).then_some(fg_pid);
    fr.by_pid.retain(|_, (_, v)| recent(v, 15_000));
    let Some(pid) = best else { return json!({"fps":null,"frametime":null,"low1":null,"app":null}) };
    let (app, v) = &fr.by_pid[&pid];
    let last1: Vec<f64> = v.iter().filter(|f| now.duration_since(f.0).as_millis() <= 1000).map(|f| f.1).collect();
    let avg = if last1.is_empty() { None } else { Some(last1.iter().sum::<f64>() / last1.len() as f64) };
    let mut sorted: Vec<f64> = v.iter().map(|f| f.1).collect();
    sorted.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    let k = (sorted.len() / 100).max(1).min(sorted.len());
    let low1 = if k == 0 { None } else { Some((1000.0 / (sorted[..k].iter().sum::<f64>() / k as f64)).round()) };
    json!({"fps": avg.map(|a| (1000.0 / a).round()), "frametime": avg.map(|a| (a * 10.0).round() / 10.0), "low1": low1, "app": app.trim_end_matches(".exe").trim_end_matches(".EXE")})
}

fn sensor(hw: &Value, name: &str, kind: &str) -> Option<f64> {
    hw["s"].as_array()?.iter().find(|s| s[0] == name && (kind.is_empty() || s[1] == kind)).and_then(|s| s[2].as_f64())
}

fn find_hw<'a>(all: &'a Value, pred: &dyn Fn(&Value) -> bool) -> Option<&'a Value> {
    for h in all.as_array()? {
        if pred(h) {
            return Some(h);
        }
        if let Some(sub) = h["sub"].as_array() {
            if let Some(s) = sub.iter().find(|s| pred(s)) {
                return Some(s);
            }
        }
    }
    None
}

/// Same sensor choices as Green Dragon Tweaks' overlay.
pub fn read_sensors(d: &Value) -> Value {
    let cpu = find_hw(d, &|h| h["t"] == "Cpu");
    let gpu = find_hw(d, &|h| h["t"].as_str().is_some_and(|t| t.starts_with("Gpu")));
    let mem = find_hw(d, &|h| h["t"] == "Memory" && h["n"].as_str().is_some_and(|n| n.to_lowercase().contains("total memory")))
        .or_else(|| find_hw(d, &|h| h["t"] == "Memory" && h["s"].as_array().is_some_and(|s| s.iter().any(|x| x[0] == "Memory"))));
    let r = |v: Option<f64>| v.map(|x| x.round());
    let cpu_clock = cpu.and_then(|c| {
        let v: Vec<f64> = c["s"].as_array()?.iter().filter(|s| s[1] == "Clock" && s[0].as_str().is_some_and(|n| n.starts_with("Core #") || n.starts_with("CPU Core #"))).filter_map(|s| s[2].as_f64()).filter(|v| *v > 0.0).collect();
        (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
    });
    json!({
        "cpuLoad": r(cpu.and_then(|c| sensor(c, "CPU Total", "Load"))),
        "cpuTemp": r(cpu.and_then(|c| sensor(c, "Core (Tctl/Tdie)", "Temperature").or_else(|| sensor(c, "CPU Package", "Temperature")))),
        "cpuClock": r(cpu_clock),
        "gpuLoad": r(gpu.and_then(|g| sensor(g, "GPU Core", "Load"))),
        "gpuTemp": r(gpu.and_then(|g| sensor(g, "GPU Core", "Temperature"))),
        "gpuClock": r(gpu.and_then(|g| sensor(g, "GPU Core", "Clock"))),
        "ram": r(mem.and_then(|m| sensor(m, "Memory", "Load"))),
        "vram": r(gpu.and_then(|g| sensor(g, "GPU Memory Used", "SmallData"))),
    })
}

/// Programs that draw frames full screen but are not games.
const NOT_GAMES: [&str; 22] = [
    "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "opera_gx.exe", "vivaldi.exe", "discord.exe", "spotify.exe", "vlc.exe",
    "mpc-hc64.exe", "mpc-be64.exe", "potplayermini64.exe", "obs64.exe", "steamwebhelper.exe", "steam.exe", "epicgameslauncher.exe", "nvidia overlay.exe",
    "claude.exe", "code.exe", "applicationframehost.exe", "video.ui.exe",
];

fn exe_of(pid: u32) -> String {
    use windows::Win32::System::Threading::*;
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
    }
}

/// The window in front covers its whole monitor (exclusive or borderless full screen).
fn foreground_fullscreen() -> bool {
    unsafe {
        let w = GetForegroundWindow();
        if w.is_invalid() {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(w, &mut r).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// A game: one the program knows (Steam/Epic/added by hand), or a full-screen program that is not on the "not a game" list.
fn is_game(exe: &str, known: &[String], fullscreen: bool) -> bool {
    if exe.is_empty() || IGNORE.contains(&exe) || NOT_GAMES.contains(&exe) {
        return false;
    }
    known.iter().any(|k| k == exe) || fullscreen
}

/// The main program writes the games it knows here; the helper reads it.
pub fn write_known_games(list: &[String]) {
    let _ = std::fs::write(host_dir().join("games.txt"), list.join("
"));
}

fn read_known_games() -> Vec<String> {
    std::fs::read_to_string(host_dir().join("games.txt")).map(|t| t.lines().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).collect()).unwrap_or_default()
}

fn foreground_pid() -> u32 {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        pid
    }
}

fn write_atomic(path: &PathBuf, text: &str) {
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Entry point of the helper process. Exits when the main program closes.
pub fn host_main(parent: u32) {
    let dir = host_dir();
    let out = dir.join("hud.json");
    let stop = dir.join("stop");
    let _ = std::fs::remove_file(&stop);
    let frames = Arc::new(Mutex::new(Frames { by_pid: HashMap::new() }));
    let sensors = Arc::new(Mutex::new(Value::Null));
    let mut errors: Vec<String> = vec![];

    let mut pm = None;
    if pm_path().exists() {
        match Command::new(pm_path())
            .args(["--output_stdout", "--no_console_stats", "--v1_metrics", "--stop_existing_session", "--session_name", PM_SESSION, "--no_track_input"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(sys::NO_WINDOW)
            .spawn()
        {
            Ok(mut child) => {
                sys::adopt(&child);
                let so = child.stdout.take();
                let fr = frames.clone();
                std::thread::spawn(move || {
                    let Some(so) = so else { return };
                    let mut cols: Option<(usize, usize)> = None;
                    for line in std::io::BufReader::new(so).lines().map_while(Result::ok) {
                        let f: Vec<&str> = line.trim().split(',').collect();
                        if f.first() == Some(&"Application") {
                            if cols.is_none() {
                                let pid = f.iter().position(|x| *x == "ProcessID");
                                let bp = f.iter().position(|x| *x == "msBetweenPresents");
                                if let (Some(p), Some(b)) = (pid, bp) {
                                    cols = Some((p, b));
                                }
                            }
                            continue;
                        }
                        let Some((pc, bc)) = cols else { continue };
                        let (Some(pid), Some(ft)) = (f.get(pc).and_then(|x| x.parse::<u32>().ok()), f.get(bc).and_then(|x| x.parse::<f64>().ok())) else { continue };
                        if !(ft > 0.0) || ft > 1000.0 {
                            continue;
                        }
                        if let Ok(mut g) = fr.lock() {
                            let e = g.by_pid.entry(pid).or_insert_with(|| (f[0].to_string(), vec![]));
                            let now = Instant::now();
                            e.1.push((now, ft));
                            let cut = e.1.iter().position(|x| now.duration_since(x.0).as_secs() <= 10).unwrap_or(e.1.len());
                            e.1.drain(..cut);
                        }
                    }
                });
                pm = Some(child);
            }
            Err(e) => errors.push(format!("FPS: {e}")),
        }
    } else {
        errors.push("Componente de FPS ausente.".into());
    }

    let mut sens_child = None;
    if lhm_dll().exists() {
        let script = SENSOR_PS.replace("param([int]$ParentPid = 0)", "$ParentPid = 0").replace("$libDir = Split-Path -Parent $MyInvocation.MyCommand.Definition", "$libDir = $env:CGD_LHM");
        if let Ok(mut child) = sys::spawn_ps(&script, &[("CGD_LHM", &lhm_dir().display().to_string())]) {
            sys::adopt(&child);
            let so = child.stdout.take();
            let s2 = sensors.clone();
            std::thread::spawn(move || {
                let Some(so) = so else { return };
                for line in std::io::BufReader::new(so).lines().map_while(Result::ok) {
                    let t = line.trim();
                    if !t.starts_with('[') {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(t) {
                        if let Ok(mut g) = s2.lock() {
                            *g = read_sensors(&v);
                        }
                    }
                }
            });
            sens_child = Some(child);
        }
    }

    let mut known = read_known_games();
    let mut last_games = Instant::now();
    loop {
        if !sys::pid_alive(parent) || stop.exists() {
            break;
        }
        let fg = foreground_pid();
        if last_games.elapsed().as_secs() >= 5 {
            known = read_known_games();
            last_games = Instant::now();
        }
        let fg_game = is_game(&exe_of(fg), &known, foreground_fullscreen());
        let fps = frames.lock().map(|mut f| compute(&mut f, fg, fg_game)).unwrap_or(Value::Null);
        let s = sensors.lock().map(|s| s.clone()).unwrap_or(Value::Null);
        let v = json!({"fps":fps,"sensors":s,"errors":errors,"pm":pm.is_some(),"at":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)});
        write_atomic(&out, &v.to_string());
        std::thread::sleep(Duration::from_millis(500));
    }
    if let Some(mut c) = pm {
        let _ = c.kill();
    }
    if let Some(mut c) = sens_child {
        let _ = c.kill();
    }
    let _ = Command::new(pm_path()).args(["--terminate_existing_session", "--session_name", PM_SESSION]).creation_flags(sys::NO_WINDOW).status();
    let _ = std::fs::remove_file(&out);
}

// ---------- in this process: basic readings when the helper is not running ----------
struct Local {
    last_idle: u64,
    last_total: u64,
}

static LOCAL: Mutex<Local> = Mutex::new(Local { last_idle: 0, last_total: 0 });

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

fn local_readings() -> Value {
    unsafe {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        let mut load = None;
        if windows::Win32::System::Threading::GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_ok() {
            let (i, t) = (ft(idle), ft(kernel) + ft(user));
            if let Ok(mut l) = LOCAL.lock() {
                if l.last_total != 0 && t > l.last_total {
                    let (di, dt) = (i - l.last_idle, t - l.last_total);
                    load = Some(((1.0 - di as f64 / dt as f64) * 100.0).round().clamp(0.0, 100.0));
                }
                l.last_idle = i;
                l.last_total = t;
            }
        }
        let mut m = windows::Win32::System::SystemInformation::MEMORYSTATUSEX { dwLength: std::mem::size_of::<windows::Win32::System::SystemInformation::MEMORYSTATUSEX>() as u32, ..Default::default() };
        let ram = windows::Win32::System::SystemInformation::GlobalMemoryStatusEx(&mut m).is_ok().then_some(m.dwMemoryLoad as f64);
        json!({"cpuLoad":load,"ram":ram})
    }
}

// ---------- helper lifetime ----------
pub struct Host {
    handle: Option<isize>,
    child: Option<std::process::Child>,
    pub declined: bool,
}

impl Host {
    pub const fn new() -> Self {
        Host { handle: None, child: None, declined: false }
    }
    pub fn running(&mut self) -> bool {
        if let Some(c) = self.child.as_mut() {
            return matches!(c.try_wait(), Ok(None));
        }
        self.handle.is_some_and(sys::process_alive)
    }
    /// Starts the helper (UAC prompt when this program is not elevated). Blocking: call from a worker thread.
    pub fn start(&mut self) -> Result<(), String> {
        if self.running() {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(host_dir().join("stop"));
        let args = format!("--hud-host {}", std::process::id());
        if sys::is_elevated() {
            let c = Command::new(&exe).args(["--hud-host", &std::process::id().to_string()]).creation_flags(sys::NO_WINDOW).spawn().map_err(|e| e.to_string())?;
            self.child = Some(c);
        } else {
            match sys::run_elevated(&exe.display().to_string(), &args, false) {
                Ok((_, h)) => self.handle = h,
                Err(e) => {
                    self.declined = true;
                    return Err(e);
                }
            }
        }
        self.declined = false;
        Ok(())
    }
    pub fn stop(&mut self) {
        let _ = std::fs::write(host_dir().join("stop"), b"1");
        self.handle = None;
        self.child = None;
    }
}

/// Latest readings: the helper's file when fresh, else what this process can read by itself.
pub fn readings() -> Value {
    let file = host_dir().join("hud.json");
    let mut v = std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let fresh = v["at"].as_u64().is_some_and(|t| now.saturating_sub(t) < 3000);
    let local = local_readings();
    if !fresh {
        v = json!({"fps":null,"sensors":{},"errors":[],"pm":false});
    }
    for k in ["cpuLoad", "ram"] {
        if v["sensors"][k].is_null() {
            v["sensors"][k] = local[k].clone();
        }
    }
    v["helper"] = json!(fresh);
    v
}

// ---------- the overlay window ----------
pub struct HudWindow {
    hwnd: HWND,
    d2d: ID2D1Factory,
    dw: IDWriteFactory,
    pub visible: bool,
    /// What the panel shows now: the next tick redraws only if this changes.
    shown: String,
}

unsafe extern "system" fn hud_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

struct Row {
    lab: String,
    val: String,
    color: D2D1_COLOR_F,
    big: bool,
}

fn rgb(hex: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: ((hex >> 16) & 255) as f32 / 255.0, g: ((hex >> 8) & 255) as f32 / 255.0, b: (hex & 255) as f32 / 255.0, a }
}

fn comma(v: f64, d: usize) -> String {
    format!("{v:.d$}").replace('.', ",")
}

fn level(v: Option<f64>, warn: f64, bad: f64) -> D2D1_COLOR_F {
    match v {
        Some(x) if x >= bad => rgb(0xf0556f, 1.0),
        Some(x) if x >= warn => rgb(0xffbd3b, 1.0),
        _ => rgb(0x52efa3, 1.0),
    }
}

fn rows(cfg: &Value, r: &Value) -> (Option<String>, Vec<Row>) {
    let it = &cfg["items"];
    let on = |k: &str| it[k].as_bool().unwrap_or(false);
    let f = &r["fps"];
    let s = &r["sensors"];
    let n = |k: &str| s[k].as_f64();
    let mut out = vec![];
    let head = on("game").then(|| f["app"].as_str().filter(|a| !a.is_empty()).unwrap_or("Crosshair Green Dragon").to_string());
    let green = rgb(0x52efa3, 1.0);
    if on("fps") || on("frametime") || on("low1") {
        if !r["helper"].as_bool().unwrap_or(false) {
            out.push(Row { lab: "FPS".into(), val: "requer administrador".into(), color: rgb(0x93b9a6, 1.0), big: false });
        } else {
            if on("fps") {
                out.push(Row { lab: "FPS".into(), val: f["fps"].as_f64().map(|v| format!("{v}")).unwrap_or("—".into()), color: green, big: true });
            }
            if on("frametime") {
                out.push(Row { lab: "Quadro".into(), val: f["frametime"].as_f64().map(|v| format!("{} ms", comma(v, 1))).unwrap_or("—".into()), color: green, big: false });
            }
            if on("low1") {
                out.push(Row { lab: "1% low".into(), val: f["low1"].as_f64().map(|v| format!("{v}")).unwrap_or("—".into()), color: green, big: false });
            }
        }
    }
    if on("cpuLoad") || on("cpuTemp") || on("cpuClock") {
        let mut p = vec![];
        if on("cpuLoad") {
            if let Some(v) = n("cpuLoad") {
                p.push(format!("{v}%"));
            }
        }
        if on("cpuTemp") {
            if let Some(v) = n("cpuTemp") {
                p.push(format!("{v}°C"));
            }
        }
        if on("cpuClock") {
            if let Some(v) = n("cpuClock") {
                p.push(format!("{} GHz", comma(v / 1000.0, 2)));
            }
        }
        out.push(Row { lab: "CPU".into(), val: if p.is_empty() { "—".into() } else { p.join(" · ") }, color: level(n("cpuTemp"), 80.0, 90.0), big: false });
    }
    if on("gpuLoad") || on("gpuTemp") || on("gpuClock") {
        let mut p = vec![];
        if on("gpuLoad") {
            if let Some(v) = n("gpuLoad") {
                p.push(format!("{v}%"));
            }
        }
        if on("gpuTemp") {
            if let Some(v) = n("gpuTemp") {
                p.push(format!("{v}°C"));
            }
        }
        if on("gpuClock") {
            if let Some(v) = n("gpuClock") {
                p.push(format!("{v} MHz"));
            }
        }
        out.push(Row { lab: "GPU".into(), val: if p.is_empty() { "—".into() } else { p.join(" · ") }, color: level(n("gpuTemp"), 80.0, 88.0), big: false });
    }
    if on("ram") {
        out.push(Row { lab: "RAM".into(), val: n("ram").map(|v| format!("{v}%")).unwrap_or("—".into()), color: level(n("ram"), 85.0, 95.0), big: false });
    }
    if on("vram") {
        out.push(Row { lab: "VRAM".into(), val: n("vram").map(|v| if v >= 1024.0 { format!("{} GB", comma(v / 1024.0, 1)) } else { format!("{v} MB") }).unwrap_or("—".into()), color: green, big: false });
    }
    (head, out)
}

impl HudWindow {
    pub fn new() -> windows::core::Result<Self> {
        unsafe {
            let class = WNDCLASSW { lpfnWndProc: Some(hud_proc), hInstance: hinstance(), lpszClassName: w!("CrosshairGreenDragonHud"), ..Default::default() };
            RegisterClassW(&class);
            let hwnd = CreateWindowExW(
                crate::sys::overlay_exstyle(),
                w!("CrosshairGreenDragonHud"),
                w!("Crosshair Green Dragon HUD"),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(hinstance()),
                None,
            )?;
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(HudWindow { hwnd, d2d, dw, visible: false, shown: String::new() })
        }
    }

    pub fn hide(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        self.shown.clear();
    }

    /// Always clears display affinity (see `Overlay::set_hidden_from_capture`: ShadowPlay stops on excluded windows).
    pub fn set_hidden_from_capture(&self, _hidden: bool) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, WDA_NONE);
        }
    }

    fn format(&self, size: f32, weight: DWRITE_FONT_WEIGHT) -> windows::core::Result<IDWriteTextFormat> {
        unsafe { self.dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("pt-BR")) }
    }

    fn measure(&self, text: &str, f: &IDWriteTextFormat) -> (f32, f32, Option<IDWriteTextLayout>) {
        unsafe {
            let w: Vec<u16> = text.encode_utf16().collect();
            match self.dw.CreateTextLayout(&w, f, 4000.0, 400.0) {
                Ok(l) => {
                    let mut m = DWRITE_TEXT_METRICS::default();
                    let _ = l.GetMetrics(&mut m);
                    (m.widthIncludingTrailingWhitespace, m.height, Some(l))
                }
                Err(_) => (0.0, 0.0, None),
            }
        }
    }

    /// Draws the panel with the current readings and shows it in the configured corner of the primary monitor.
    pub fn render(&mut self, cfg: &Value, r: &Value) {
        // Same text, same settings, same screen: nothing to redraw (no Direct2D work, no window update).
        let (head, list) = rows(cfg, r);
        let mut key = format!("{cfg}|{head:?}|{}", unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() });
        for row in &list {
            key.push('|');
            key.push_str(&row.lab);
            key.push('=');
            key.push_str(&row.val);
        }
        if self.visible && key == self.shown {
            return;
        }
        if self.try_render(cfg, r).is_ok() {
            self.shown = key;
        }
    }

    fn try_render(&mut self, cfg: &Value, readings: &Value) -> windows::core::Result<()> {
        unsafe {
            let scale = windows::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0;
            let fs = match cfg["size"].as_str().unwrap_or("md") {
                "sm" => 11.0,
                "lg" => 15.0,
                _ => 12.5,
            } * scale;
            let alpha = cfg["opacity"].as_f64().unwrap_or(0.74) as f32;
            let horizontal = cfg["layout"] == "horizontal";
            let (head, list) = rows(cfg, readings);
            let lab_f = self.format(fs, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let val_f = self.format(fs, DWRITE_FONT_WEIGHT_BOLD)?;
            let big_f = self.format(fs * 1.35, DWRITE_FONT_WEIGHT_BOLD)?;
            let head_f = self.format(fs * 0.8, DWRITE_FONT_WEIGHT_BOLD)?;
            let pad_x = fs * 0.95;
            let pad_y = fs * 0.7;
            let gap = fs * 1.4;
            let line = fs * 1.55;

            // layout
            struct Placed {
                layout: IDWriteTextLayout,
                x: f32,
                y: f32,
                color: D2D1_COLOR_F,
            }
            let mut placed: Vec<Placed> = vec![];
            let (mut w, h);
            let head_txt = head.map(|t| t.to_uppercase());
            if horizontal {
                let mut x = pad_x;
                let row_h = line * 1.2;
                if let Some(t) = &head_txt {
                    let (tw, th, l) = self.measure(t, &head_f);
                    if let Some(l) = l {
                        placed.push(Placed { layout: l, x, y: (row_h - th) / 2.0 + pad_y * 0.6, color: rgb(0x2dd4bf, 1.0) });
                    }
                    x += tw + fs * 1.1;
                }
                for r in &list {
                    let (lw, lh, ll) = self.measure(&r.lab, &lab_f);
                    let (vw, vh, vl) = self.measure(&r.val, if r.big { &big_f } else { &val_f });
                    if let Some(l) = ll {
                        placed.push(Placed { layout: l, x, y: (row_h - lh) / 2.0 + pad_y * 0.6, color: rgb(0x93b9a6, 1.0) });
                    }
                    x += lw + fs * 0.45;
                    if let Some(l) = vl {
                        placed.push(Placed { layout: l, x, y: (row_h - vh) / 2.0 + pad_y * 0.6, color: r.color });
                    }
                    x += vw + fs * 1.1;
                }
                w = x - fs * 1.1 + pad_x;
                h = row_h + pad_y * 1.2;
            } else {
                let mut y = pad_y;
                w = 0.0;
                if let Some(t) = &head_txt {
                    let (tw, th, l) = self.measure(t, &head_f);
                    if let Some(l) = l {
                        placed.push(Placed { layout: l, x: pad_x, y, color: rgb(0x2dd4bf, 1.0) });
                    }
                    w = w.max(tw);
                    y += th + fs * 0.3;
                }
                let measured: Vec<_> = list.iter().map(|r| (self.measure(&r.lab, &lab_f), self.measure(&r.val, if r.big { &big_f } else { &val_f }), r)).collect();
                let content_w = measured.iter().map(|((lw, _, _), (vw, _, _), _)| lw + gap + vw).fold(w, f32::max);
                for ((_, lh, ll), (vw, vh, vl), r) in measured {
                    let rh = line.max(vh);
                    if let Some(l) = ll {
                        placed.push(Placed { layout: l, x: pad_x, y: y + (rh - lh) / 2.0 + if r.big { fs * 0.12 } else { 0.0 }, color: rgb(0x93b9a6, 1.0) });
                    }
                    if let Some(l) = vl {
                        placed.push(Placed { layout: l, x: pad_x + content_w - vw, y: y + (rh - vh) / 2.0, color: r.color });
                    }
                    y += rh;
                }
                w = content_w + pad_x * 2.0;
                h = y + pad_y;
            }
            let (iw, ih) = (w.ceil().max(20.0) as i32 + 2, h.ceil().max(16.0) as i32 + 2);

            // surface
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: iw, biHeight: -ih, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let old = SelectObject(mem, dib.into());
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                // On the processor: the card would load its whole driver in here (60 MB) and compete with the game.
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = self.d2d.CreateDCRenderTarget(&props)?;
            rt.BindDC(mem, &RECT { left: 0, top: 0, right: iw, bottom: ih })?;
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: 1.0, top: 1.0, right: iw as f32 - 1.0, bottom: ih as f32 - 1.0 }, radiusX: 11.0 * scale, radiusY: 11.0 * scale };
            let bg = rt.CreateSolidColorBrush(&rgb(0x050e09, alpha), None)?;
            rt.FillRoundedRectangle(&rr, &bg);
            let border = rt.CreateSolidColorBrush(&rgb(0x25d07a, alpha * 0.55), None)?;
            rt.DrawRoundedRectangle(&rr, &border, 1.0, None);
            for p in &placed {
                let b = rt.CreateSolidColorBrush(&p.color, None)?;
                rt.DrawTextLayout(windows_numerics::Vector2 { X: p.x + 1.0, Y: p.y + 1.0 }, &p.layout, &b, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
            let _ = rt.EndDraw(None, None);

            // position: corner of the primary monitor's work area
            let mut wa = RECT::default();
            let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
            let m = (14.0 * scale) as i32;
            let corner = cfg["corner"].as_str().unwrap_or("top-right");
            let x = if corner.contains("right") { wa.right - iw - m } else { wa.left + m };
            let y = if corner.contains("bottom") { wa.bottom - ih - m } else { wa.top + m };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let _ = UpdateLayeredWindow(self.hwnd, Some(screen), Some(&POINT { x, y }), Some(&SIZE { cx: iw, cy: ih }), Some(mem), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA);
            SelectObject(mem, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            if !self.visible {
                // Background test mode counts it as shown but keeps it off the screen.
                if !crate::sys::background() {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                self.visible = true;
            }
            crate::sys::raise_overlay(self.hwnd);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensors_are_read_like_the_original_overlay() {
        let snap = json!([
            {"n":"AMD Ryzen 7","t":"Cpu","s":[["CPU Total","Load",23.4],["Core (Tctl/Tdie)","Temperature",61.2],["Core #1","Clock",4400.0],["Core #2","Clock",4600.0]],"sub":[]},
            {"n":"NVIDIA RTX","t":"GpuNvidia","s":[["GPU Core","Load",97.0],["GPU Core","Temperature",70.0],["GPU Core","Clock",2700.0],["GPU Memory Used","SmallData",6144.0]],"sub":[]},
            {"n":"Total Memory","t":"Memory","s":[["Memory","Load",48.6]],"sub":[]}
        ]);
        let r = read_sensors(&snap);
        assert_eq!(r["cpuLoad"], 23.0);
        assert_eq!(r["cpuTemp"], 61.0);
        assert_eq!(r["cpuClock"], 4500.0);
        assert_eq!(r["gpuTemp"], 70.0);
        assert_eq!(r["vram"], 6144.0);
        assert_eq!(r["ram"], 49.0);
    }

    #[test]
    fn only_games_count() {
        let known = vec!["cs2.exe".to_string()];
        assert!(is_game("cs2.exe", &known, false));
        assert!(is_game("hunt.exe", &known, true));
        assert!(!is_game("hunt.exe", &known, false));
        assert!(!is_game("chrome.exe", &known, true));
        assert!(!is_game("explorer.exe", &known, true));
    }

    #[test]
    fn fps_from_frame_times() {
        let mut f = Frames { by_pid: HashMap::new() };
        let now = Instant::now();
        let v: Vec<(Instant, f64)> = (0..120).map(|i| (now - Duration::from_millis(990 - i * 8), if i == 5 { 50.0 } else { 8.0 })).collect();
        f.by_pid.insert(42, ("game.exe".into(), v));
        assert_eq!(compute(&mut f, 42, false)["fps"], Value::Null);
        let r = compute(&mut f, 42, true);
        assert_eq!(r["app"], "game");
        assert!(r["fps"].as_f64().unwrap() > 100.0);
        assert_eq!(r["low1"], 20.0);
    }
}
