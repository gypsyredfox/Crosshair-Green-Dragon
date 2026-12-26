//! "Clipes": keeps the last seconds of the screen (replay buffer) and records without a limit.
//! Video: Desktop Duplication (ddagrab, on the GPU) + hardware encoder (NVENC/AMF/QSV) or Media Foundation.
//! Audio: the PC sound through WASAPI loopback, captured here and piped to FFmpeg.
//! FFmpeg (LGPL, official FFmpeg-Builds) is downloaded on demand and accepted only if its SHA-256 matches the published one.
use crate::sys::{self, emit};
use serde_json::{json, Value};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// FFmpeg major version the capture was tested with; preferred while the official release still offers it.
const FF_MAJOR: u32 = 9;
const FF_MASTER: &str = "ffmpeg-master-latest-win64-lgpl-shared.zip";
const FF_BASE: &str = "https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/";
const FILE: &str = "clips.json";

fn ff_dir() -> PathBuf {
    sys::tools_dir().join("ffmpeg")
}
/// Places where an FFmpeg is already on this PC: this program's own copy, then Green Dragon Tweaks'
/// (same official build), so it is never downloaded twice.
fn candidates() -> Vec<PathBuf> {
    let mut v = vec![ff_dir().join("ffmpeg.exe")];
    if let Ok(roaming) = std::env::var("APPDATA") {
        v.push(PathBuf::from(roaming).join("Green Dragon Tweaks").join("tools").join("ffmpeg").join("ffmpeg.exe"));
    }
    v
}
fn ffmpeg() -> PathBuf {
    candidates().into_iter().find(|p| p.exists()).unwrap_or_else(|| ff_dir().join("ffmpeg.exe"))
}
pub fn installed() -> bool {
    candidates().iter().any(|p| p.exists())
}

/// "Captura ligada" is remembered: it stays on, across restarts, until the user turns it off.
pub fn keep_on() -> bool {
    config()["keepOn"].as_bool().unwrap_or(false)
}
pub fn set_keep_on(on: bool) {
    let mut c = config();
    c["keepOn"] = json!(on);
    sys::save_json(FILE, &c);
}
pub fn is_running() -> bool {
    STATE.lock().map(|s| s.buffer.is_some()).unwrap_or(false) || STARTING.load(Ordering::SeqCst)
}

// ---------- settings ----------
pub fn config() -> Value {
    // toast: on-screen notice when a clip is saved; maxGb: folder limit (0 = no limit, oldest clips go to the
    // Recycle Bin); pauseOutsideGames: the buffer stops while no game is in front; gpuMode: "max" (realtime GPU
    // priority, smoothest clips) or "balanced" (high priority, leaves more room to a game at 100% GPU).
    let mut c = json!({"buffer":30,"quality":"balanced","fps":60,"res":"1080","audio":"all","folder":"","autoStart":false,"mic":"","hkSave":"Alt+Home","hkRec":"Alt+End",
        "toast":true,"toastCorner":"top-right","maxGb":0,"pauseOutsideGames":false,"gpuMode":"max"});
    if let Some(o) = sys::load_json(FILE).as_object() {
        for (k, v) in o {
            c[k] = v.clone();
        }
    }
    if c["folder"].as_str().unwrap_or("").is_empty() {
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
        c["folder"] = json!(PathBuf::from(home).join("Videos").join("Crosshair Green Dragon Clipes").display().to_string());
    }
    c
}

pub fn set_config(p: &Value) -> Value {
    let mut c = config();
    if let Some(b) = p["buffer"].as_u64().filter(|b| [15, 30, 60, 120, 180, 300].contains(b)) {
        c["buffer"] = json!(b);
    }
    if let Some(q) = p["quality"].as_str().filter(|q| ["light", "balanced", "high"].contains(q)) {
        c["quality"] = json!(q);
    }
    if let Some(f) = p["fps"].as_u64().filter(|f| [30, 60].contains(f)) {
        c["fps"] = json!(f);
    }
    if let Some(r) = p["res"].as_str().filter(|r| ["720", "1080", "1440", "orig"].contains(r)) {
        c["res"] = json!(r);
    }
    if let Some(a) = p["audio"].as_str().filter(|a| ["all", "none"].contains(a)) {
        c["audio"] = json!(a);
    }
    if let Some(m) = p["mic"].as_str().filter(|m| !m.contains('"') && m.len() < 256) {
        c["mic"] = json!(m);
    }
    if let Some(f) = p["folder"].as_str().filter(|f| !f.is_empty()) {
        c["folder"] = json!(f);
    }
    if let Some(a) = p["autoStart"].as_bool() {
        c["autoStart"] = json!(a);
    }
    for k in ["toast", "pauseOutsideGames"] {
        if let Some(b) = p[k].as_bool() {
            c[k] = json!(b);
        }
    }
    if let Some(v) = p["toastCorner"].as_str().filter(|v| ["top-right", "top-left", "bottom-right", "bottom-left"].contains(v)) {
        c["toastCorner"] = json!(v);
    }
    if let Some(v) = p["maxGb"].as_u64().filter(|v| [0, 10, 20, 50, 100].contains(v)) {
        c["maxGb"] = json!(v);
    }
    if let Some(v) = p["gpuMode"].as_str().filter(|v| ["max", "balanced"].contains(v)) {
        c["gpuMode"] = json!(v);
    }
    for k in ["hkSave", "hkRec"] {
        if let Some(h) = p[k].as_str().filter(|h| sys::parse_hotkey(h).is_some()) {
            c[k] = json!(h);
        }
    }
    sys::save_json(FILE, &c);
    c
}

// ---------- install ----------
/// Picks the build from the published checksum list as (file name, SHA-256). The official release drops old versions
/// (9.0 gave way to 9.1), so the name is never fixed: newest of the tested major, then newest of all, then master.
fn pick_build(sums: &str) -> Option<(String, String)> {
    let mut best: Option<((bool, u32, u32), String, String)> = None;
    let mut master = None;
    for line in sums.lines() {
        let mut it = line.split_whitespace();
        let (Some(hash), Some(name)) = (it.next(), it.next()) else { continue };
        let name = name.trim_start_matches('*');
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let hash = hash.to_lowercase();
        if name == FF_MASTER {
            master = Some((name.to_string(), hash));
            continue;
        }
        let Some((ver, tail)) = name.strip_prefix("ffmpeg-n").and_then(|r| r.split_once("-latest-win64-lgpl-shared-")) else { continue };
        let Some((major, minor)) = ver.split_once('.').and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?))) else { continue };
        if tail.strip_suffix(".zip") != Some(ver) {
            continue;
        }
        let rank = (major == FF_MAJOR, major, minor);
        if best.as_ref().is_none_or(|b| rank > b.0) {
            best = Some((rank, name.to_string(), hash));
        }
    }
    best.map(|(_, n, h)| (n, h)).or(master)
}

/// Downloads the chosen build and returns the zip, already checked against its official SHA-256.
fn download_ffmpeg() -> Result<PathBuf, String> {
    let sums = sys::download_text(&format!("{FF_BASE}checksums.sha256"))?;
    let (name, expected) = pick_build(&sums).ok_or("Não achei a soma de verificação oficial do FFmpeg.")?;
    let zip = sys::tools_dir().join(&name);
    let got = sys::download(&format!("{FF_BASE}{name}"), &zip, |n, t| emit(json!({"ev":"clipsProgress","stage":"download","n":n,"t":t})))?;
    if got != expected {
        let _ = std::fs::remove_file(&zip);
        return Err("O arquivo baixado não confere com a soma SHA-256 oficial. Descartado.".into());
    }
    Ok(zip)
}

pub fn install() -> Value {
    if installed() {
        return json!({"ev":"clipsInstalled","ok":true});
    }
    let fail = |e: String| json!({"ev":"clipsInstalled","ok":false,"error":e});
    // The "latest" release is republished every day: a file can vanish or change between the checksum list and the
    // download, so each attempt starts again from a fresh list.
    let mut result = Err(String::new());
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(3));
        }
        result = download_ffmpeg();
        if result.is_ok() {
            break;
        }
    }
    let zip = match result {
        Ok(z) => z,
        Err(e) => return fail(e),
    };
    emit(json!({"ev":"clipsProgress","stage":"extract"}));
    let tmp = sys::tools_dir().join("ff-extract");
    let ok = sys::expand_zip(&zip, &tmp);
    let _ = std::fs::remove_file(&zip);
    if ok {
        let (_, _) = sys::run_ps(
            "$b = Get-ChildItem -LiteralPath $env:CGD_SRC -Recurse -Directory -Filter bin | Select-Object -First 1; Remove-Item -LiteralPath $env:CGD_DST -Recurse -Force -EA SilentlyContinue; New-Item -ItemType Directory -Force -Path $env:CGD_DST | Out-Null; Copy-Item -Path (Join-Path $b.FullName '*') -Destination $env:CGD_DST -Force",
            &[("CGD_SRC", &tmp.display().to_string()), ("CGD_DST", &ff_dir().display().to_string())],
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
    if installed() {
        json!({"ev":"clipsInstalled","ok":true})
    } else {
        fail("Não foi possível extrair o FFmpeg.".into())
    }
}

// ---------- encoder ----------
static ENCODER: Mutex<Option<String>> = Mutex::new(None);

fn nvidia_encodes() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let Ok(mut c) = Command::new(exe).args(["--record", "probe", &(primary_monitor() as isize).to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(sys::NO_WINDOW).spawn() else { return false };
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(8) {
        if let Ok(Some(s)) = c.try_wait() {
            return s.success();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = c.kill();
    let _ = c.wait();
    false
}

fn encoder() -> String {
    if let Some(e) = ENCODER.lock().ok().and_then(|g| g.clone()) {
        return e;
    }
    let mut pick = "h264_mf".to_string();
    // NVIDIA first, asked directly: FFmpeg's test below has to wait for the card, and with a game at 100% it took 45 s,
    // or failed and left the whole session with a worse encoder.
    let nvidia = nvidia_encodes();
    if nvidia {
        pick = "h264_nvenc".into();
    }
    for e in ["h264_nvenc", "h264_amf", "h264_qsv", "h264_mf"].into_iter().filter(|_| !nvidia) {
        let ok = Command::new(ffmpeg())
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=black:s=1280x720:d=0.2", "-c:v", e, "-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(sys::NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            pick = e.to_string();
            break;
        }
    }
    if let Ok(mut g) = ENCODER.lock() {
        *g = Some(pick.clone());
    }
    pick
}

/// How frames get from the screen to the encoder.
/// - `Wgc`: Windows.Graphics.Capture (FFmpeg's gfxcapture). Each frame carries the time it was really shown, it is
///   captured at the monitor's refresh rate and then resampled to the clip's fps, and scaling happens on the GPU.
///   Measured during a GPU-bound game (Hunt at 112 fps, GPU 100%): 97% of the 60 fps output frames were fresh images,
///   against 41% with Desktop Duplication (2026-11-15).
/// - `Gpu`: Desktop Duplication (ddagrab) straight into the hardware encoder, native resolution only.
/// - `Cpu`: Desktop Duplication copied to system memory and scaled there; works with any encoder, but stutters in heavy games.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Path_ {
    Wgc,
    Gpu,
    Cpu,
    /// Windows.Graphics.Capture of the game window alone. Only used by `heal`, while that game fills the screen.
    Win,
    /// Our own recorder on NVIDIA cards (recorder.rs): FFmpeg only adds the sound and writes the file.
    Native,
}

/// Encoders that take Direct3D 11 frames straight from the capture.
fn gpu_capable(enc: &str) -> bool {
    matches!(enc, "h264_nvenc" | "h264_amf")
}

/// The primary screen in real pixels (independent of Windows scaling) and its refresh rate.
#[derive(Clone, Copy)]
struct Screen {
    w: u32,
    h: u32,
    hz: u32,
}

fn screen() -> Screen {
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe { EnumDisplaySettingsW(windows::core::PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool();
    if ok && dm.dmPelsHeight > 0 && dm.dmPelsWidth > 0 {
        Screen { w: dm.dmPelsWidth, h: dm.dmPelsHeight, hz: if dm.dmDisplayFrequency > 1 { dm.dmDisplayFrequency } else { 60 } }
    } else {
        Screen { w: 1920, h: 1080, hz: 60 }
    }
}

fn screen_height() -> u32 {
    screen().h
}

/// Handle of the primary monitor, for gfxcapture (index order is not guaranteed to start with the primary).
fn primary_monitor() -> u64 {
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    unsafe { MonitorFromPoint(windows::Win32::Foundation::POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY).0 as u64 }
}

/// The height asked for in the settings, or None for "original".
fn wanted_height(c: &Value) -> Option<u32> {
    c["res"].as_str().unwrap_or("1080").parse().ok()
}

/// Output size for a wanted height on this screen: same aspect, even numbers (the encoder needs them).
fn scaled_size(s: Screen, h: u32) -> (u32, u32) {
    let h = h.min(s.h) & !1;
    let w = ((s.w as u64 * h as u64 + s.h as u64 / 2) / s.h as u64) as u32 & !1;
    (w, h)
}

/// The order in which capture paths are tried.
fn paths_to_try(enc: &str) -> Vec<Path_> {
    if enc == "h264_nvenc" && native_ready() {
        vec![Path_::Native, Path_::Wgc, Path_::Gpu, Path_::Cpu]
    } else if gpu_capable(enc) {
        vec![Path_::Wgc, Path_::Gpu, Path_::Cpu]
    } else {
        vec![Path_::Cpu]
    }
}

/// Times our own recorder did not start, or ended soon after, and when the last one was. At three FFmpeg's takes over,
/// but not for good: only ours stays smooth with the card at 100%, so it gets one more chance after a while.
static NATIVE_FAILS: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));
const NATIVE_REST: Duration = Duration::from_secs(120);

fn native_failed() {
    if let Ok(mut f) = NATIVE_FAILS.lock() {
        *f = (f.0 + 1, Some(Instant::now()));
    }
}
fn native_ready() -> bool {
    NATIVE_FAILS.lock().is_ok_and(|f| may_try_native(f.0, f.1.map(|t| t.elapsed())))
}
fn may_try_native(fails: u32, since_last: Option<Duration>) -> bool {
    fails < 3 || since_last.is_none_or(|t| t >= NATIVE_REST)
}

/// The path that worked last time, so later starts do not retry the ones that failed on this PC.
static GOOD_PATH: Mutex<Option<(String, Path_)>> = Mutex::new(None);

fn enc_args(enc: &str, c: &Value, path: Path_) -> Vec<String> {
    let fps = c["fps"].as_u64().unwrap_or(60) as f64;
    let screen = screen_height();
    let h = match (path, wanted_height(c)) {
        (Path_::Gpu, _) | (_, None) => screen,
        (_, Some(w)) => w.min(screen),
    } as f64;
    let base = match c["quality"].as_str().unwrap_or("balanced") {
        "light" => 6.0,
        "high" => 22.0,
        _ => 12.0,
    } * (h / 1080.0)
        * (fps / 60.0);
    let br = format!("{}M", (base.round() as u64).max(3));
    let mut a: Vec<String> = ["-fps_mode", "cfr", "-r", &(fps as u64).to_string(), "-c:v", enc, "-b:v", &br, "-maxrate", &br, "-bufsize", &br, "-g", &((fps as u64) * 2).to_string()].iter().map(|s| s.to_string()).collect();
    if path == Path_::Cpu {
        // On the GPU paths the frames stay in video memory; asking for a pixel format here would pull them back.
        a.extend(["-pix_fmt", "nv12"].iter().map(|s| s.to_string()));
    }
    let extra: &[&str] = match enc {
        // No B-frames and no lookahead: same quality at this bitrate for gameplay, ~240 MB less memory in the
        // recorder and less GPU work beside the game (measured 2026-11-15: 728 → 487 MB private at 3440×1440).
        "h264_nvenc" => &["-preset", "p4", "-rc", "cbr", "-bf", "0", "-rc-lookahead", "0"],
        "h264_amf" => &["-quality", "speed", "-rc", "cbr"],
        "h264_qsv" => &["-preset", "veryfast"],
        _ => &["-hw_encoding", "1", "-rate_control", "cbr"],
    };
    a.extend(extra.iter().map(|s| s.to_string()));
    a
}

fn video_filter(c: &Value, path: Path_) -> String {
    let fps = c["fps"].as_u64().unwrap_or(60);
    // The hardware encoder turns the screen's RGB into BT.601 limited-range video; the frames say "RGB, full range",
    // which would be written into the file and make some players show wrong colours. Only the labels change here.
    let tags = "setparams=range=tv:colorspace=bt470bg:color_primaries=bt709:color_trc=iec61966-2-1";
    let dda = format!("ddagrab=output_idx=0:framerate={fps}:draw_mouse=1");
    match path {
        Path_::Wgc | Path_::Win | Path_::Native => {
            let s = screen();
            // Captured at the monitor's own rate (never below the clip's fps); "-r" then picks the freshest frame for
            // each output slot, so no slot repeats an image the game had already replaced.
            let rate = s.hz.clamp(fps as u32, 240);
            let size = match wanted_height(c).filter(|&h| h < s.h) {
                Some(h) => {
                    let (w, h) = scaled_size(s, h);
                    format!(":width={w}:height={h}:resize_mode=scale:scale_mode=bicubic")
                }
                None => String::new(),
            };
            let source = if path == Path_::Win { format!("hwnd={}", GAME_HWND.load(Ordering::SeqCst)) } else { format!("hmonitor={}", primary_monitor()) };
            format!("gfxcapture={source}:max_framerate={rate}:capture_cursor=1{size},{tags}[v]")
        }
        // While healing, repeated frames are left for FFmpeg to add, so the new ones can be counted.
        Path_::Gpu if forced() == Some(Path_::Gpu) => format!("{dda}:dup_frames=0,{tags}[v]"),
        Path_::Gpu => format!("{dda},{tags}[v]"),
        Path_::Cpu => match wanted_height(c) {
            Some(h) => format!("{dda},hwdownload,format=bgra,scale=-2:{h}:flags=bicubic,format=nv12[v]"),
            None => format!("{dda},hwdownload,format=bgra,format=nv12[v]"),
        },
    }
}

/// CPU priority for the recorder, set at start.
fn boost(child: &Child) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::Threading::{SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS};
    unsafe {
        let _ = SetPriorityClass(windows::Win32::Foundation::HANDLE(child.as_raw_handle()), ABOVE_NORMAL_PRIORITY_CLASS);
    }
}

/// GPU scheduling priority for the recorder, so a game holding the GPU at 100% cannot starve the capture and the encoder.
/// Windows accepts it only after the process has opened the GPU (right after launch it answers "invalid parameter"),
/// so this runs once FFmpeg is capturing. Realtime first (what made the capture smooth in the 2026-11-15 measurements),
/// High when Windows refuses it. Returns the class Windows reports afterwards (5 realtime, 4 high, 2 normal, 0 unknown).
fn gpu_priority(child: &Child) -> i32 {
    // "Equilibrado" stops at High: the game keeps first claim on a saturated GPU.
    let classes: &[i32] = if config()["gpuMode"] == "balanced" { &[4] } else { &[5, 4] };
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let h = HANDLE(child.as_raw_handle());
    unsafe {
        let Ok(gdi) = LoadLibraryW(windows::core::w!("gdi32.dll")) else { return 0 };
        let (Some(set), Some(get)) = (
            GetProcAddress(gdi, windows::core::s!("D3DKMTSetProcessSchedulingPriorityClass")),
            GetProcAddress(gdi, windows::core::s!("D3DKMTGetProcessSchedulingPriorityClass")),
        ) else {
            return 0;
        };
        let set: unsafe extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(set);
        let get: unsafe extern "system" fn(HANDLE, *mut i32) -> i32 = std::mem::transmute(get);
        for &class in classes {
            // A few tries: the process may still be opening the GPU.
            for _ in 0..5 {
                if set(h, class) == 0 {
                    let mut now = 0;
                    return if get(h, &mut now) == 0 { now } else { class };
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let mut now = 0;
        if get(h, &mut now) == 0 { now } else { 0 }
    }
}

// ---------- PC audio (WASAPI loopback) ----------
struct Audio {
    stop: Arc<AtomicBool>,
    pipe: String,
    /// The device stopped answering (unplugged): the stream carries silence until the buffer restarts.
    lost: Arc<AtomicBool>,
    /// Windows id of the output device being recorded, to notice when the default one changes.
    device: String,
}

/// Id of the current default output device (None if there is none).
fn default_output_id() -> Option<String> {
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let id = dev.GetId().ok()?;
        let s = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const _));
        s
    }
}

/// The instant that is time zero for the picture, the PC sound and the microphone of one recording.
#[derive(Clone, Copy)]
struct Zero {
    /// Windows' performance counter in 100 ns units: the clock WASAPI stamps sound with.
    qpc: u64,
    /// The same instant as seconds since 1970: the clock FFmpeg's filters can read.
    unix: f64,
}

pub fn qpc_now() -> u64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (c as i128 * 10_000_000 / f.max(1) as i128) as u64
}

impl Zero {
    fn now() -> Zero {
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        Zero { qpc: qpc_now(), unix }
    }
    /// Which sample of a stream that began at zero belongs to this instant.
    fn sample_at(&self, qpc: u64, rate: u32) -> i64 {
        ((qpc as i128 - self.qpc as i128) * rate as i128 / 10_000_000) as i64
    }
    /// Puts the picture on this clock: FFmpeg would otherwise call its first image zero, however late it came.
    fn picture(&self) -> String {
        format!("setpts='0*if(eq(N,0),st(0,RTCTIME/1000000-{:.6}-PTS*TB),0)+PTS+ld(0)/TB'", self.unix)
    }
}

/// Keeps a sound stream on the clock. Without it, each hiccup or a device clock slightly off added a delay that stayed.
#[derive(Default)]
struct Keeper {
    drift: f64,
}

/// What to do with a block: silence before it, frames cut from its start, and one frame more (1) or less (-1) to follow the clock.
#[derive(Debug, PartialEq, Default)]
struct Place {
    silence: u64,
    skip: u64,
    nudge: i8,
}

impl Keeper {
    fn place(&mut self, written: u64, target: i64, frames: u64, rate: u32) -> Place {
        let diff = target - written as i64;
        let jump = rate as i64 / 25;
        if diff.abs() > jump {
            self.drift = 0.0;
            return if diff > 0 { Place { silence: diff as u64, ..Place::default() } } else { Place { skip: (-diff as u64).min(frames), ..Place::default() } };
        }
        // Timestamps shake by a few ms: only the average counts, and one frame at a time is not heard.
        self.drift += (diff as f64 - self.drift) / 50.0;
        let limit = rate as f64 * 0.003;
        let nudge = if self.drift > limit { 1 } else if self.drift < -limit { -1 } else { 0 };
        Place { nudge, ..Place::default() }
    }
}

/// Where a sound stream comes from.
#[derive(Clone)]
enum Source {
    Pc,
    /// A microphone, by the name the list shows.
    Mic(String),
}

/// The microphone with this name (None: not plugged in, or not one Windows' audio service offers).
unsafe fn mic_device(en: &windows::Win32::Media::Audio::IMMDeviceEnumerator, name: &str) -> Option<windows::Win32::Media::Audio::IMMDevice> {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::*;
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };
    let all = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).ok()?;
    (0..all.GetCount().ok()?).filter_map(|i| all.Item(i).ok()).find(|d| {
        d.OpenPropertyStore(windows::Win32::System::Com::STGM_READ).and_then(|p| p.GetValue(&FRIENDLY_NAME)).is_ok_and(|v| v.to_string() == name)
    })
}

/// Starts sound capture on its own thread. Returns the format, and a sender for FFmpeg's input once it exists.
fn start_audio(source: Source, zero: Zero) -> Option<(u32, u32, std::sync::mpsc::Sender<isize>, Audio)> {
    let (fmt_tx, fmt_rx) = std::sync::mpsc::channel::<Option<(u32, u32, String)>>();
    let (in_tx, in_rx) = std::sync::mpsc::channel::<isize>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let lost = Arc::new(AtomicBool::new(false));
    let lost2 = lost.clone();
    std::thread::spawn(move || unsafe {
        use windows::Win32::Media::Audio::*;
        use windows::Win32::System::Com::*;
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let setup = (|| -> windows::core::Result<(IAudioClient, IAudioCaptureClient, u32, u32, bool, u32, String)> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let (dev, flags) = match &source {
                Source::Pc => (en.GetDefaultAudioEndpoint(eRender, eConsole)?, AUDCLNT_STREAMFLAGS_LOOPBACK),
                Source::Mic(name) => (mic_device(&en, name).ok_or_else(windows::core::Error::empty)?, 0),
            };
            let id = dev.GetId()?;
            let device = id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id.0 as *const _));
            let ac: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let fmt = ac.GetMixFormat()?;
            let f = &*fmt;
            let (tag, ch, rate, bits) = (f.wFormatTag, f.nChannels as u32, f.nSamplesPerSec, f.wBitsPerSample as u32);
            let is_float = tag == 3 || (tag == 0xFFFE && bits == 32);
            ac.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, fmt, None)?;
            let cc: IAudioCaptureClient = ac.GetService()?;
            CoTaskMemFree(Some(fmt as *const _));
            Ok((ac, cc, rate, ch, is_float, bits, device))
        })();
        let Ok((ac, cc, rate, ch, is_float, bits, device)) = setup else {
            let _ = fmt_tx.send(None);
            return;
        };
        let _ = fmt_tx.send(Some((rate, ch, device)));
        let Ok(pipe) = in_rx.recv_timeout(Duration::from_secs(10)) else { return };
        // Waits for FFmpeg to open the pipe (Capture::stop opens it itself if FFmpeg never did, to release this wait).
        let _ = windows::Win32::System::Pipes::ConnectNamedPipe(windows::Win32::Foundation::HANDLE(pipe as *mut _), None);
        let mut out = {
            use std::os::windows::io::FromRawHandle;
            std::fs::File::from_raw_handle(pipe as *mut _)
        };
        if stop2.load(Ordering::Relaxed) || ac.Start().is_err() {
            return;
        }
        let frame_bytes = (ch * 4) as usize;
        let mut keeper = Keeper::default();
        let mut written: u64 = 0;
        let mut buf: Vec<u8> = vec![];
        'run: while !stop2.load(Ordering::Relaxed) {
            loop {
                // The device can vanish mid-game (headset unplugged): the stream then keeps going with silence
                // below, and the flag makes the buffer restart on the new default device.
                let pkt = match cc.GetNextPacketSize() {
                    Ok(p) => p,
                    Err(_) => {
                        lost2.store(true, Ordering::Relaxed);
                        break;
                    }
                };
                if pkt == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut stamp = 0u64;
                if cc.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut stamp)).is_err() {
                    lost2.store(true, Ordering::Relaxed);
                    break;
                }
                let need = frames as usize * frame_bytes;
                buf.resize(need, 0);
                if flags & 2 != 0 || data.is_null() {
                    buf.fill(0);
                } else if is_float {
                    std::ptr::copy_nonoverlapping(data, buf.as_mut_ptr(), need);
                } else {
                    let n = (frames * ch) as usize;
                    let src = std::slice::from_raw_parts(data, n * (bits as usize / 8));
                    for i in 0..n {
                        let v = match bits {
                            16 => i16::from_le_bytes([src[i * 2], src[i * 2 + 1]]) as f32 / 32768.0,
                            24 => (((src[i * 3] as i32) << 8 | (src[i * 3 + 1] as i32) << 16 | (src[i * 3 + 2] as i32) << 24) >> 8) as f32 / 8_388_608.0,
                            _ => i32::from_le_bytes([src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]]) as f32 / 2_147_483_648.0,
                        };
                        buf[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                let _ = cc.ReleaseBuffer(frames);
                // When this block sounded. A driver may not say (flag 4) or say nonsense: then it is the time it arrived.
                let now = qpc_now();
                let length = frames as u64 * 10_000_000 / rate as u64;
                let said = flags & 4 == 0 && stamp <= now + 1_000_000 && now.saturating_sub(stamp) < 30_000_000;
                let place = keeper.place(written, zero.sample_at(if said { stamp } else { now.saturating_sub(length) }, rate), frames as u64, rate);
                let mut left = place.silence;
                while left > 0 {
                    let n = left.min(rate as u64);
                    if out.write_all(&vec![0u8; n as usize * frame_bytes]).is_err() {
                        break 'run;
                    }
                    left -= n;
                }
                let from = place.skip as usize * frame_bytes;
                let to = if place.nudge < 0 && need > frame_bytes { need - frame_bytes } else { need };
                if out.write_all(&buf[from..to.max(from)]).is_err() {
                    break 'run;
                }
                if place.nudge > 0 && need >= frame_bytes && out.write_all(&buf[need - frame_bytes..]).is_err() {
                    break 'run;
                }
                written = (written + place.silence + frames as u64 - place.skip).saturating_add_signed(place.nudge as i64);
            }
            // Nothing playing: silence, but never up to this very moment, because sound still on its way belongs there.
            let due = (zero.sample_at(qpc_now(), rate) - rate as i64 * 15 / 100).max(0) as u64;
            if due > written + (rate as u64 * 3 / 100) {
                let gap = (due - written).min(rate as u64) as usize;
                let silence = vec![0u8; gap * frame_bytes];
                if out.write_all(&silence).is_err() {
                    break;
                }
                written += gap as u64;
            }
            let _ = out.flush();
            std::thread::sleep(Duration::from_millis(40));
        }
        let _ = ac.Stop();
    });
    let (rate, ch, device) = fmt_rx.recv_timeout(Duration::from_secs(5)).ok().flatten()?;
    Some((rate, ch, in_tx, Audio { stop, pipe: String::new(), lost, device }))
}

/// A named pipe FFmpeg reads the PC sound from. Its standard input stays free, so a recording can be ended
/// the clean way (the "q" key), which writes the last seconds and closes the file properly.
fn audio_pipe() -> Option<(String, isize)> {
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_OUTBOUND;
    use windows::Win32::System::Pipes::{CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_WAIT};
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let name = format!(r"\\.\pipe\cgd-audio-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
    let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let h = unsafe { CreateNamedPipeW(windows::core::PCWSTR(w.as_ptr()), PIPE_ACCESS_OUTBOUND, PIPE_TYPE_BYTE | PIPE_WAIT, 1, 1 << 20, 0, 0, None) };
    if h.is_invalid() {
        None
    } else {
        Some((name, h.0 as isize))
    }
}

/// (when, frames written, frames that were repeats) as FFmpeg reports them once a second.
type Progress = Arc<Mutex<std::collections::VecDeque<(Instant, u64, u64)>>>;

struct Capture {
    child: Child,
    /// Our own recorder, when the picture comes from it.
    recorder: Option<Child>,
    /// The pipe its video goes through.
    picture_pipe: Option<String>,
    audio: Option<Audio>,
    mic: Option<Audio>,
    progress: Progress,
    err: Arc<Mutex<String>>,
    began: Instant,
}

impl Capture {
    /// Ends FFmpeg. `graceful` asks it to finish (needed for recordings, so the end is not lost); otherwise it is killed.
    fn stop(self) {
        self.finish(false)
    }
    fn stop_gracefully(self) {
        self.finish(true)
    }
    fn finish(mut self, graceful: bool) {
        let mut done = false;
        if graceful {
            if let Some(mut si) = self.child.stdin.take() {
                let _ = si.write_all(b"q");
                let _ = si.flush();
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(8) {
                    if !matches!(self.child.try_wait(), Ok(None)) {
                        done = true;
                        break;
                    }
                    // Now and then it hears the request only after the next picture or sound: with nothing more to come,
                    // it closes the file at once.
                    if t.elapsed() > Duration::from_millis(1500) {
                        if let Some(r) = self.recorder.as_mut() {
                            let _ = r.kill();
                        }
                        for a in [&self.audio, &self.mic].into_iter().flatten() {
                            a.stop.store(true, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        if !done {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Some(mut r) = self.recorder.take() {
            let _ = r.kill();
            let _ = r.wait();
        }
        // Same as the sound below: if FFmpeg never opened the pipe, its thread is still waiting.
        if let Some(p) = self.picture_pipe.take() {
            let _ = std::fs::OpenOptions::new().read(true).open(p);
        }
        for a in [self.audio.take(), self.mic.take()].into_iter().flatten() {
            a.stop.store(true, Ordering::Relaxed);
            // If FFmpeg died before opening the sound pipe, the sound thread is still waiting for it: connect once to release it.
            if !a.pipe.is_empty() {
                let _ = std::fs::OpenOptions::new().read(true).open(&a.pipe);
            }
        }
    }
    fn new_images(&self) -> Option<f64> {
        self.progress.lock().ok().and_then(|p| new_images_per_second(&p))
    }
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None)) && self.recorder.as_mut().is_none_or(|r| matches!(r.try_wait(), Ok(None)))
    }
    fn error(&self) -> String {
        self.err.lock().map(|e| e.trim().chars().rev().take(300).collect::<String>().chars().rev().collect()).unwrap_or_default()
    }
}

/// Images per second that really came from the screen over the last seconds; the file always has its full frame rate,
/// with repeats filling what is missing, so only this number shows a stuttering clip. None without enough samples.
fn new_images_per_second(p: &std::collections::VecDeque<(Instant, u64, u64)>) -> Option<f64> {
    let (last, first) = (p.back()?, p.front()?);
    let secs = last.0.duration_since(first.0).as_secs_f64();
    if secs < 3.5 {
        return None;
    }
    Some(last.1.saturating_sub(first.1).saturating_sub(last.2.saturating_sub(first.2)) as f64 / secs)
}

/// Reads FFmpeg's "-progress" lines, keeping about five seconds of them.
fn follow_progress(out: std::process::ChildStdout, progress: Progress) {
    use std::io::BufRead;
    let (mut frame, mut dup) = (0u64, 0u64);
    for line in std::io::BufReader::with_capacity(512, out).lines() {
        let Ok(line) = line else { break };
        match line.split_once('=') {
            Some(("frame", v)) => frame = v.trim().parse().unwrap_or(frame),
            Some(("dup_frames", v)) => dup = v.trim().parse().unwrap_or(dup),
            Some(("progress", _)) => {
                if let Ok(mut p) = progress.lock() {
                    p.push_back((Instant::now(), frame, dup));
                    while p.len() > 6 {
                        p.pop_front();
                    }
                }
            }
            _ => {}
        }
    }
}

/// Microphones FFmpeg can record (DirectShow names, the same ones Windows shows).
pub fn mics() -> Value {
    if !installed() {
        return json!({"ev":"clipsMics","list":[]});
    }
    let out = Command::new(ffmpeg())
        .args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(sys::NO_WINDOW)
        .output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
    json!({"ev":"clipsMics","list":parse_dshow_audio(&text)})
}

fn parse_dshow_audio(text: &str) -> Vec<String> {
    let mut list = vec![];
    let mut audio_section = false;
    for line in text.lines() {
        if line.contains("DirectShow audio devices") {
            audio_section = true;
            continue;
        }
        if line.contains("DirectShow video devices") {
            audio_section = false;
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let (Some(a), Some(b)) = (line.find('"'), line.rfind('"')) else { continue };
        if b <= a {
            continue;
        }
        let tail = &line[b + 1..];
        if tail.contains("(audio)") || (audio_section && !tail.contains("(video)")) {
            let name = line[a + 1..b].to_string();
            if !name.is_empty() && !list.contains(&name) {
                list.push(name);
            }
        }
    }
    list
}

/// FFmpeg up to 9.0 takes "-thread_queue_size" on inputs; 9.1 kept it for outputs only and refuses the whole command.
/// Asked once per copy of FFmpeg, with silence as the input.
fn input_queue_args() -> &'static [&'static str] {
    static OK: Mutex<Option<(PathBuf, bool)>> = Mutex::new(None);
    let ff = ffmpeg();
    let known = OK.lock().ok().and_then(|g| g.clone()).filter(|(p, _)| *p == ff).map(|(_, ok)| ok);
    let ok = known.unwrap_or_else(|| {
        let ok = Command::new(&ff)
            .args(["-hide_banner", "-loglevel", "error", "-thread_queue_size", "1024", "-f", "lavfi", "-i", "anullsrc", "-t", "0.01", "-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(sys::NO_WINDOW)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if let Ok(mut g) = OK.lock() {
            *g = Some((ff, ok));
        }
        ok
    });
    if ok { &["-thread_queue_size", "1024"] } else { &[] }
}

fn spawn_capture(out_args: &[String], use_mic: bool, path: Path_) -> Result<Capture, String> {
    let c = config();
    let enc = encoder();
    let queue = input_queue_args();
    let native = path == Path_::Native;
    // PC sound: captured here and handed to FFmpeg through a named pipe (without the pipe, the clip is made without it).
    let zero = Zero::now();
    let open = |s: Source| start_audio(s, zero).and_then(|a| audio_pipe().map(|p| (a, p)));
    let audio = if c["audio"] == "all" { open(Source::Pc) } else { None };
    let mic = c["mic"].as_str().filter(|m| use_mic && !m.is_empty()).map(str::to_string);
    // The microphone goes the same way as the PC sound. Only one that Windows' audio service does not offer is opened by
    // FFmpeg itself, which starts it late and counts its time apart.
    let own_mic = mic.clone().and_then(|m| open(Source::Mic(m)));
    // One filter thread: the graph only tags frames that stay on the GPU, so more threads are just idle wake-ups.
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y", "-nostats", "-progress", "pipe:1", "-stats_period", "1", "-filter_complex_threads", "1"].iter().map(|s| s.to_string()).collect();
    for ((rate, ch, _, _), (name, _)) in [&audio, &own_mic].into_iter().flatten() {
        args.extend(queue.iter().map(|s| s.to_string()));
        args.extend(["-f", "f32le", "-ar", &rate.to_string(), "-ac", &ch.to_string(), "-i", name].iter().map(|s| s.to_string()));
    }
    if let Some(m) = mic.as_ref().filter(|_| own_mic.is_none()) {
        args.extend(queue.iter().map(|s| s.to_string()));
        args.extend(["-f", "dshow", "-audio_buffer_size", "50", "-i"].iter().map(|s| s.to_string()));
        args.push(format!("audio={m}"));
    }
    let picture_pipe = if native { Some(audio_pipe().ok_or("canal do vídeo")?) } else { None };
    let sounds = audio.is_some() as usize + mic.is_some() as usize;
    if let Some((name, _)) = &picture_pipe {
        args.extend(queue.iter().map(|s| s.to_string()));
        // Known format: a short look is enough, so the sound is not kept waiting.
        args.extend(["-probesize", "500000", "-analyzeduration", "200000", "-f", "ivf", "-i", name].iter().map(|s| s.to_string()));
    }
    // PC sound and microphone are mixed into one track; either one alone is used as it is.
    let picture = video_filter(&c, path).replace("[v]", &format!(",{}[v]", zero.picture()));
    let (filter, amap) = match (audio.is_some(), mic.is_some()) {
        (true, true) => (format!("{};[0:a][1:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[a]", picture), Some("[a]".to_string())),
        (true, false) | (false, true) => (picture, Some("0:a".to_string())),
        (false, false) => (picture, None),
    };
    if native {
        // The picture arrives ready; only the two sounds may need mixing.
        if sounds == 2 {
            args.extend(["-filter_complex".to_string(), "[0:a][1:a]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0[a]".into()]);
        }
        args.extend(["-map".to_string(), format!("{sounds}:v")]);
    } else {
        args.extend(["-filter_complex".to_string(), filter, "-map".into(), "[v]".into()]);
    }
    if let Some(m) = amap {
        args.extend(["-map".to_string(), m]);
        args.extend(["-c:a", "aac", "-b:a", "160k", "-ac", "2", "-ar", "48000"].iter().map(|s| s.to_string()));
    }
    if native {
        args.extend(["-c:v", "copy", "-bsf:v", "setts=ts=PTS"].iter().map(|s| s.to_string()));
    } else {
        args.extend(enc_args(&enc, &c, path));
    }
    args.extend(out_args.iter().cloned());
    let mut child = Command::new(ffmpeg())
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(sys::NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    sys::adopt(&child);
    boost(&child);
    let progress = Progress::default();
    let mut recorder = None;
    let pipe_name = picture_pipe.as_ref().map(|p| p.0.clone());
    if let Some((name, handle)) = picture_pipe {
        match start_recorder(&c, zero, handle, progress.clone()) {
            Ok(r) => recorder = Some(r),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                // Lets go of the thread waiting for FFmpeg on this pipe, if it never opened it.
                let _ = std::fs::OpenOptions::new().read(true).open(&name);
                for p in [&audio, &own_mic].into_iter().flatten() {
                    p.0 .3.stop.store(true, Ordering::Relaxed);
                }
                return Err(e);
            }
        }
    }
    if let Some(out) = child.stdout.take() {
        // Of a picture that is only copied, FFmpeg cannot tell the repeats: the recorder itself reports them.
        let p = if native { Progress::default() } else { progress.clone() };
        let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || follow_progress(out, p));
    }
    let err = Arc::new(Mutex::new(String::new()));
    if let Some(mut se) = child.stderr.take() {
        let err2 = err.clone();
        std::thread::spawn(move || {
            let mut b = [0u8; 1024];
            while let Ok(n) = std::io::Read::read(&mut se, &mut b) {
                if n == 0 {
                    break;
                }
                if let Ok(mut e) = err2.lock() {
                    e.push_str(&String::from_utf8_lossy(&b[..n]));
                    let len = e.len();
                    if len > 4000 {
                        *e = e[len - 2000..].to_string();
                    }
                }
            }
        });
    }
    let connect = |x: Option<((u32, u32, std::sync::mpsc::Sender<isize>, Audio), (String, isize))>| {
        x.map(|((_, _, tx, mut a), (name, h))| {
            let _ = tx.send(h);
            a.pipe = name;
            a
        })
    };
    let (audio, mic) = (connect(audio), connect(own_mic));
    Ok(Capture { child, recorder, picture_pipe: pipe_name, audio, mic, progress, err, began: Instant::now() })
}

/// Starts "--record" and passes its video on to FFmpeg's pipe.
fn start_recorder(c: &Value, zero: Zero, pipe: isize, progress: Progress) -> Result<Child, String> {
    let s = screen();
    let fps = c["fps"].as_u64().unwrap_or(60) as u32;
    let (w, h) = match wanted_height(c).filter(|&h| h < s.h) {
        Some(h) => scaled_size(s, h),
        None => (s.w & !1, s.h & !1),
    };
    let bitrate = enc_args("h264_nvenc", c, Path_::Native).iter().skip_while(|a| *a != "-b:v").nth(1).and_then(|b| b.trim_end_matches('M').parse::<u32>().ok()).unwrap_or(12) * 1_000_000;
    let job = crate::recorder::Job { monitor: primary_monitor() as isize, fps, w, h, bitrate, zero: zero.qpc, may_realtime: c["gpuMode"] != "balanced" };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // The test binary is not the recorder: testes/sync.py says where one is.
    #[cfg(test)]
    let exe = std::env::var_os("CGD_SYNC_REC").map(PathBuf::from).unwrap_or(exe);
    let mut child = Command::new(exe).args(job.args()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(sys::NO_WINDOW).spawn().map_err(|e| e.to_string())?;
    sys::adopt(&child);
    boost(&child);
    if let Some(mut video) = child.stdout.take() {
        let _ = std::thread::Builder::new().stack_size(256 * 1024).spawn(move || {
            use std::os::windows::io::FromRawHandle;
            let mut out = unsafe {
                let _ = windows::Win32::System::Pipes::ConnectNamedPipe(windows::Win32::Foundation::HANDLE(pipe as *mut _), None);
                std::fs::File::from_raw_handle(pipe as *mut _)
            };
            let mut b = vec![0u8; 128 * 1024];
            while let Ok(n) = std::io::Read::read(&mut video, &mut b) {
                if n == 0 || out.write_all(&b[..n]).is_err() {
                    break;
                }
            }
        });
    }
    if let Some(log) = child.stderr.take() {
        let _ = std::thread::Builder::new().stack_size(64 * 1024).spawn(move || {
            use std::io::BufRead;
            let (mut slots, mut repeats, mut low, mut said) = (0u64, 0u64, 0u32, None::<Instant>);
            for line in std::io::BufReader::with_capacity(512, log).lines() {
                let Ok(line) = line else { break };
                let Some(rest) = line.strip_prefix("s ") else {
                    note(&format!("gravador: {}", line.strip_prefix("n ").unwrap_or(&line)));
                    continue;
                };
                let n: Vec<u64> = rest.split(' ').filter_map(|v| v.parse().ok()).collect();
                let &[all, new, class] = n.as_slice() else { continue };
                slots += all;
                repeats += all.saturating_sub(new);
                GPU_PRIORITY.store(class as i32, Ordering::SeqCst);
                if let Ok(mut p) = progress.lock() {
                    p.push_back((Instant::now(), slots, repeats));
                    while p.len() > 6 {
                        p.pop_front();
                    }
                }
                // For the diagnosis only; a still screen also gives few new images.
                low = if new * 100 < fps as u64 * 42 { low + 1 } else { 0 };
                if low == 5 && said.is_none_or(|t| t.elapsed() > Duration::from_secs(120)) {
                    said = Some(Instant::now());
                    note(&format!("gravador: {new} imagens novas/s de {fps}, prioridade {class}"));
                }
            }
        });
    }
    Ok(child)
}

// ---------- replay buffer and recording ----------
struct State {
    buffer: Option<(Capture, Instant)>,
    rec: Option<(Capture, Instant, String)>,
    auto_for: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State { buffer: None, rec: None, auto_for: None });

fn seg_dir() -> PathBuf {
    std::env::temp_dir().join("cgd-clips-buffer")
}

/// Starts FFmpeg and waits until it is really capturing. If the chosen microphone cannot be opened
/// (unplugged, renamed), capture still starts with the PC sound and the result says so.
fn start_capture(out: &[String]) -> Result<(Capture, Option<String>), String> {
    let c = config();
    let enc = encoder();
    let wanted = wanted_height(&c);
    let screen = screen_height();
    let mut order = paths_to_try(&enc);
    if let Some((e, p)) = GOOD_PATH.lock().ok().and_then(|g| g.clone()) {
        // Our own recorder always gets its chance first, while it has not failed too often.
        if e == enc && order.contains(&p) && order[0] != Path_::Native {
            order.retain(|x| *x != p);
            order.insert(0, p);
        }
    }
    if let Some(p) = forced().filter(|_| gpu_capable(&enc)) {
        order.retain(|x| *x != p);
        order.insert(0, p);
    }
    let wants_mic = !c["mic"].as_str().unwrap_or("").is_empty();
    let mics: &[bool] = if wants_mic { &[true, false] } else { &[false] };
    let mut last = String::new();
    for &path in &order {
        for &mic in mics {
            let mut cap = match spawn_capture(out, mic, path) {
                Ok(c) => c,
                Err(e) if path == Path_::Native => {
                    last = e;
                    native_failed();
                    break;
                }
                Err(e) => return Err(e),
            };
            std::thread::sleep(Duration::from_millis(1500));
            // Our recorder says once a second what it recorded: silence means it is not working on this PC.
            let t = Instant::now();
            while path == Path_::Native && cap.alive() && cap.progress.lock().is_ok_and(|p| p.is_empty()) && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(100));
            }
            let works = cap.alive() && (path != Path_::Native || cap.progress.lock().is_ok_and(|p| !p.is_empty()));
            if works {
                // A path chosen by `heal` is for this game only.
                if forced().is_none() {
                    if let Ok(mut g) = GOOD_PATH.lock() {
                        *g = Some((enc.clone(), path));
                    }
                }
                if path != Path_::Native {
                    GPU_PRIORITY.store(gpu_priority(&cap.child), Ordering::SeqCst);
                }
                LAST_PATH.store(path as u8, Ordering::SeqCst);
                let mut notes: Vec<&str> = vec![];
                if wants_mic && !mic {
                    notes.push("O microfone escolhido não pôde ser aberto; a captura seguiu só com o som do PC.");
                }
                if path == Path_::Gpu && wanted.is_some_and(|h| h < screen) {
                    notes.push("Esta placa de vídeo não reduz a resolução durante a captura; o clipe sai na resolução da tela, para não travar o jogo.");
                }
                if path == Path_::Cpu && gpu_capable(&enc) {
                    notes.push("A captura direta pela placa de vídeo falhou; usando a CPU, que pode engasgar em jogos pesados.");
                }
                return Ok((cap, if notes.is_empty() { None } else { Some(notes.join(" ")) }));
            }
            last = cap.error();
            cap.stop();
            if path == Path_::Native {
                // With a microphone, it may be the microphone: only the try without it counts.
                if !mic {
                    native_failed();
                }
                note(&format!("gravador próprio não iniciou: {last}"));
            }
        }
    }
    Err(if last.is_empty() { "erro do FFmpeg".into() } else { last })
}

/// What the running recorder got: GPU class (5 realtime, 4 high, 2 normal, 0 unknown) and capture path (0 Wgc, 1 Gpu, 2 Cpu, 3 Win, 4 Native).
static GPU_PRIORITY: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static LAST_PATH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(255);

/// Only one start at a time: a start takes a few seconds, and a second one meanwhile would run two recorders over the same buffer.
static STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct StartGuard;
impl Drop for StartGuard {
    fn drop(&mut self) {
        STARTING.store(false, Ordering::SeqCst);
    }
}

pub fn start_buffer() -> Value {
    start_buffer_from(None)
}

/// The capture that ended by itself: when, since when it recorded, and the height of its video.
static BROKE: Mutex<Option<(Instant, Instant, u32)>> = Mutex::new(None);

/// Brings back a capture that ended by itself, going on after what it had recorded: a stumble of the video driver in the
/// middle of a match must not empty the clip.
pub fn resume_buffer() -> Value {
    let broke = BROKE.lock().ok().and_then(|mut b| b.take());
    match broke.filter(|b| b.0.elapsed() < Duration::from_secs(60) && b.2 == output_height(&config())) {
        Some((_, since, _)) => {
            note("captura religada, com o que já estava guardado");
            start_buffer_from(Some(since))
        }
        None => start_buffer(),
    }
}

/// `keep`: goes on after the pieces already recorded (since that moment), so a change of capture does not empty the clip.
fn start_buffer_from(keep: Option<Instant>) -> Value {
    if STATE.lock().map(|s| s.buffer.is_some()).unwrap_or(false) {
        return json!({"ok":true});
    }
    if STARTING.swap(true, Ordering::SeqCst) {
        return json!({"ok":true,"starting":true});
    }
    let _guard = StartGuard;
    if !installed() {
        return json!({"ok":false,"error":"Baixe o componente de gravação primeiro."});
    }
    let c = config();
    let dir = seg_dir();
    let next = if keep.is_some() {
        segments().last().and_then(|s| s.0.file_stem()?.to_str()?.strip_prefix("seg")?.parse::<u64>().ok()).map_or(0, |n| n + 1)
    } else {
        let _ = std::fs::remove_dir_all(&dir);
        0
    };
    let _ = std::fs::create_dir_all(&dir);
    // Timestamps run on across segments (no reset), so the saved clip is one continuous stream.
    // The ring keeps SLACK more segments than a clip takes, so none is overwritten while a clip is being written.
    let wrap = segments_for(c["buffer"].as_u64().unwrap_or(30)) + SLACK;
    let out: Vec<String> = ["-f", "segment", "-segment_time", "2", "-segment_wrap", &wrap.to_string(), "-segment_start_number", &next.to_string(), "-segment_format", "mpegts"].iter().map(|s| s.to_string()).chain([dir.join("seg%03d.ts").display().to_string()]).collect();
    let (cap, warning) = match start_capture(&out) {
        Ok(x) => x,
        Err(e) => return json!({"ok":false,"error":format!("A captura não iniciou: {e}")}),
    };
    if let Ok(mut s) = STATE.lock() {
        s.buffer = Some((cap, keep.unwrap_or_else(Instant::now)));
    }
    json!({"ok":true,"warning":warning})
}

pub fn stop_buffer() -> Value {
    // Turned off on purpose: no longer "paused waiting for a game".
    PAUSED.store(false, Ordering::SeqCst);
    let b = STATE.lock().ok().and_then(|mut s| {
        s.auto_for = None;
        s.buffer.take()
    });
    if let Some((cap, _)) = b {
        cap.stop();
    }
    json!({"ok":true})
}

/// "<prefix> <date time>.mp4", with " (2)", " (3)"… when two are made in the same second, so none overwrites another.
fn unique(folder: &Path, prefix: &str) -> PathBuf {
    let base = format!("{prefix} {}", sys::timestamp());
    let mut p = folder.join(format!("{base}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = folder.join(format!("{base} ({n}).mp4"));
        n += 1;
    }
    p
}

/// Segments of 2 s a clip of `buffer` seconds takes (one extra for the one being written).
fn segments_for(buffer: u64) -> u64 {
    (buffer + 1) / 2 + 1
}
const SLACK: u64 = 8;

/// The buffer's segments, oldest first.
fn segments() -> Vec<(PathBuf, std::time::SystemTime)> {
    let mut segs: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(seg_dir())
        .map(|r| r.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "ts") && e.file_name().to_string_lossy().starts_with("seg")).filter_map(|e| {
            // Asked of the file itself: the folder still says "empty" for the piece being written, and the clip lost its last
            // instants, up to two seconds before the key was pressed.
            let m = std::fs::metadata(e.path()).ok()?;
            if m.len() > 0 { Some((e.path(), m.modified().ok()?)) } else { None }
        }).collect())
        .unwrap_or_default();
    segs.sort_by_key(|s| s.1);
    segs
}

/// One save at a time: a second press while the first is still writing is ignored.
static SAVING: AtomicBool = AtomicBool::new(false);

/// How much of a piece still being written can be used: up to where its last picture or sound begins, because that one may
/// be there only in part and would show as a smear at the end of the clip. None when nothing before it is complete.
fn whole_pictures(ts: &[u8]) -> Option<usize> {
    const PACKET: usize = 188;
    let mut starts = ts.chunks_exact(PACKET).enumerate().rev().filter(|(_, p)| {
        let pid = (p[1] as u16 & 0x1F) << 8 | p[2] as u16;
        p[0] == 0x47 && p[1] & 0x40 != 0 && (0x100..0x1000).contains(&pid)
    });
    let cut = starts.next()?.0 * PACKET;
    starts.next().map(|_| cut)
}

pub fn save_clip() -> Value {
    let running = STATE.lock().map(|s| s.buffer.is_some()).unwrap_or(false);
    if !running {
        return json!({"ok":false,"error":"A captura está desligada."});
    }
    if SAVING.swap(true, Ordering::SeqCst) {
        return json!({"ok":false,"busy":true,"error":"Ainda salvando o clipe anterior."});
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            SAVING.store(false, Ordering::SeqCst);
        }
    }
    let _done = Done;
    let c = config();
    // What was on screen when the key was pressed is still on its way to the disk.
    std::thread::sleep(Duration::from_millis(400));
    let take = segments_for(c["buffer"].as_u64().unwrap_or(30)) as usize;
    let segs: Vec<_> = segments().into_iter().rev().take(take).collect::<Vec<_>>().into_iter().rev().collect();
    if segs.is_empty() {
        return json!({"ok":false,"error":"Ainda não há imagem gravada. Espere alguns segundos."});
    }
    let folder = PathBuf::from(c["folder"].as_str().unwrap_or("."));
    let _ = std::fs::create_dir_all(&folder);
    let out = unique(&folder, "Clipe");
    // The segments are one MPEG-TS stream cut in pieces: joined byte for byte, FFmpeg reads them as a single
    // stream, sees both video and sound from the start, and keeps the timeline continuous.
    // Each piece restarts the TS continuity counters, so FFmpeg flags the first packet of each one as damaged;
    // those packets are intact (and are the keyframes), so they must NOT be discarded.
    let mut segs = segs;
    let end = seg_dir().join("fim.ts");
    if let Some(last) = segs.pop() {
        match std::fs::read(&last.0).ok().and_then(|b| whole_pictures(&b).map(|n| b[..n].to_vec())) {
            Some(b) if std::fs::write(&end, &b).is_ok() => segs.push((end.clone(), last.1)),
            // Nothing complete in it yet: the clip ends with the piece before.
            _ if !segs.is_empty() => {}
            _ => segs.push(last),
        }
    }
    let joined = format!("concat:{}", segs.iter().map(|(p, _)| p.display().to_string()).collect::<Vec<_>>().join("|"));
    let r = Command::new(ffmpeg())
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&joined)
        .args(["-map", "0:v:0", "-map", "0:a?", "-c", "copy", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart"])
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(sys::NO_WINDOW)
        .output();
    let ok = r.as_ref().map(|o| o.status.success()).unwrap_or(false);
    if ok && std::fs::metadata(&out).map(|m| m.len() > 0).unwrap_or(false) {
        // What the notice shows: how much was kept (the buffer, or less if capture started more recently).
        let age = STATE.lock().ok().and_then(|s| s.buffer.as_ref().map(|b| b.1.elapsed().as_secs())).unwrap_or(0);
        let seconds = age.min(c["buffer"].as_u64().unwrap_or(30)).max(1);
        let pruned = prune(&folder, c["maxGb"].as_u64().unwrap_or(0), &out);
        json!({"ok":true,"file":out.display().to_string(),"seconds":seconds,"height":output_height(&c),"fps":c["fps"].as_u64().unwrap_or(60),
            "lowDiskGb":low_disk(&folder),"pruned":pruned})
    } else {
        let _ = std::fs::remove_file(&out);
        let why = r.map(|o| String::from_utf8_lossy(&o.stderr).trim().chars().take(200).collect::<String>()).unwrap_or_default();
        json!({"ok":false,"error":format!("Falha ao salvar o clipe. {why}").trim().to_string()})
    }
}

pub fn toggle_record() -> Value {
    let current = STATE.lock().ok().and_then(|mut s| s.rec.take());
    if let Some((cap, since, file)) = current {
        cap.stop_gracefully();
        let folder = PathBuf::from(config()["folder"].as_str().unwrap_or("."));
        let pruned = prune(&folder, config()["maxGb"].as_u64().unwrap_or(0), Path::new(&file));
        return json!({"ok":true,"recording":false,"file":file,"seconds":since.elapsed().as_secs(),"pruned":pruned});
    }
    if !installed() {
        return json!({"ok":false,"error":"Baixe o componente de gravação primeiro."});
    }
    let c = config();
    let folder = PathBuf::from(c["folder"].as_str().unwrap_or("."));
    let _ = std::fs::create_dir_all(&folder);
    let file = unique(&folder, "Gravação").display().to_string();
    let out: Vec<String> = vec!["-movflags".into(), "+frag_keyframe+empty_moov+default_base_moof".into(), "-f".into(), "mp4".into(), file.clone()];
    let (cap, warning) = match start_capture(&out) {
        Ok(x) => x,
        Err(e) => {
            let _ = std::fs::remove_file(&file);
            return json!({"ok":false,"recording":false,"error":format!("A gravação não iniciou: {e}")});
        }
    };
    if let Ok(mut s) = STATE.lock() {
        s.rec = Some((cap, Instant::now(), file.clone()));
    }
    json!({"ok":true,"recording":true,"file":file,"warning":warning,"lowDiskGb":low_disk(&folder),"hkRec":c["hkRec"]})
}

/// Height a clip would have with the current settings (for the notice preview).
pub fn sample_height() -> u32 {
    output_height(&config())
}

/// Height of the video being captured now (what a saved clip will have).
fn output_height(c: &Value) -> u32 {
    let screen = screen_height();
    match (LAST_PATH.load(Ordering::SeqCst), wanted_height(c)) {
        (1, _) | (_, None) => screen,
        (_, Some(h)) => h.min(screen),
    }
}

/// Free space in GB on the clips drive when it is below 2 GB (None when there is enough, or it cannot be read).
fn low_disk(folder: &Path) -> Option<f64> {
    sys::free_bytes(folder).filter(|b| *b < 2 * 1024 * 1024 * 1024).map(|b| (b as f64 / 1073741824.0 * 10.0).round() / 10.0)
}

/// The program's own clips and recordings in `folder` ("Clipe …" / "Gravação …"), oldest first, with sizes.
fn own_videos(folder: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut v: Vec<_> = std::fs::read_dir(folder)
        .map(|r| {
            r.flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    (n.starts_with("Clipe ") || n.starts_with("Gravação ")) && n.to_lowercase().ends_with(".mp4")
                })
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    Some((e.path(), m.len(), m.modified().ok()?))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|x| x.2);
    v
}

/// Keeps the program's videos under `max_gb` (0 = no limit) by sending the oldest to the Recycle Bin, never the
/// file just saved and never files the program did not create. Returns how many were moved.
fn prune(folder: &Path, max_gb: u64, keep: &Path) -> usize {
    if max_gb == 0 {
        return 0;
    }
    let limit = max_gb * 1024 * 1024 * 1024;
    let vids = own_videos(folder);
    let mut total: u64 = vids.iter().map(|v| v.1).sum();
    let mut out = vec![];
    for (p, size, _) in vids {
        if total <= limit {
            break;
        }
        if p == keep {
            continue;
        }
        total -= size;
        out.push(p);
    }
    let n = out.len();
    if n > 0 && sys::recycle(&out) {
        n
    } else {
        0
    }
}

/// "Pausar fora dos jogos": stops the buffer while no game is in front and starts it again when one is.
/// Only acts when capture is meant to be on (kept on, or started for a game) and the option is set.
pub fn game_focus(in_game: bool) -> bool {
    let c = config();
    if !c["pauseOutsideGames"].as_bool().unwrap_or(false) || !installed() {
        return false;
    }
    let paused = PAUSED.load(Ordering::SeqCst);
    let rec = STATE.lock().map(|s| s.rec.is_some()).unwrap_or(false);
    if !in_game && !paused && is_running() && !rec {
        PAUSED.store(true, Ordering::SeqCst);
        stop_buffer_keep_auto();
        return true;
    }
    if in_game && paused {
        PAUSED.store(false, Ordering::SeqCst);
        return start_buffer()["ok"].as_bool().unwrap_or(false);
    }
    false
}

/// A recording without limit is in progress (the replay buffer alone does not count).
pub fn is_recording() -> bool {
    STATE.lock().map(|s| s.rec.is_some()).unwrap_or(false)
}

/// "Pausar fora dos jogos" is on and nothing blocks it (a recording in progress keeps the buffer running).
pub fn can_pause() -> bool {
    config()["pauseOutsideGames"].as_bool().unwrap_or(false) && installed() && !STATE.lock().map(|s| s.rec.is_some()).unwrap_or(false)
}

// ---------- stuttering clips ----------
// The game can run at 118 fps while the capture gets 3 to 10 new images a second (clips of 2026-12-20 and 21: good for
// 40 s, then starved, with the same recorder running). It depends on what else is using the GPU, so there is no single
// best capture path: the recorder is measured while a game is in front, and when it starves the other paths are tried
// and the best one measured stays until the game leaves.

/// The path `heal` chose, tried first by `start_capture`.
static FORCED: Mutex<Option<Path_>> = Mutex::new(None);
static GAME_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn forced() -> Option<Path_> {
    FORCED.lock().ok().and_then(|f| *f)
}
fn force(p: Option<Path_>) {
    if let Ok(mut f) = FORCED.lock() {
        *f = p;
    }
}

#[derive(Default)]
struct Health {
    /// Checks in a row with too few new images.
    bad: u8,
    /// Checks in a row without the game in front.
    away: u8,
    /// New images per second each path gave in this game.
    scores: Vec<(Path_, f64)>,
    /// All paths were tried: nothing changes before this moment.
    rest_until: Option<Instant>,
}
static HEALTH: Mutex<Option<Health>> = Mutex::new(None);

#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// Restart the capture on this path (None: the usual order).
    Switch(Option<Path_>),
}

/// The decision, apart from the machine so it can be tested. `images` is None when it cannot be measured yet.
fn next_step(h: &mut Health, now: Instant, path: Path_, images: Option<f64>, fps: f64, game: bool, chosen: bool) -> Step {
    if !game {
        h.bad = 0;
        h.away = h.away.saturating_add(1);
        // Out of the game for good (a quick Alt+Tab changes nothing): back to the whole screen.
        if h.away == 3 {
            *h = Health { away: 3, ..Health::default() };
            if chosen {
                return Step::Switch(None);
            }
        }
        return Step::Nothing;
    }
    h.away = 0;
    let Some(images) = images else { return Step::Nothing };
    // Below 25 of 60 (or 12 of 30) is visible stutter; a game locked at 30 fps stays above it.
    if images >= fps * 0.42 {
        h.bad = 0;
        return Step::Nothing;
    }
    h.bad += 1;
    // The first bad reading only reinforces the GPU priority; a loading screen passes by the second one.
    if h.bad < 2 || h.rest_until.is_some_and(|t| now < t) {
        return Step::Nothing;
    }
    h.bad = 0;
    if h.rest_until.take().is_some() {
        h.scores.clear();
    }
    h.scores.retain(|s| s.0 != path);
    h.scores.push((path, images));
    if let Some(p) = [Path_::Win, Path_::Gpu, Path_::Wgc].into_iter().find(|p| !h.scores.iter().any(|s| s.0 == *p)) {
        return Step::Switch(Some(p));
    }
    h.rest_until = Some(now + Duration::from_secs(300));
    let best = h.scores.iter().fold((path, images), |b, s| if s.1 > b.1 { *s } else { b }).0;
    if best == path { Step::Nothing } else { Step::Switch(Some(best)) }
}

/// Windows may hand the recorder back to the normal GPU class, or the class may not have been accepted at the start
/// (PC still booting): it is put back here, without waiting.
fn keep_gpu_priority(process: isize) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let want = if config()["gpuMode"] == "balanced" { 4 } else { 5 };
    unsafe {
        let Ok(gdi) = LoadLibraryW(windows::core::w!("gdi32.dll")) else { return };
        let (Some(set), Some(get)) = (
            GetProcAddress(gdi, windows::core::s!("D3DKMTSetProcessSchedulingPriorityClass")),
            GetProcAddress(gdi, windows::core::s!("D3DKMTGetProcessSchedulingPriorityClass")),
        ) else {
            return;
        };
        let set: unsafe extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(set);
        let get: unsafe extern "system" fn(HANDLE, *mut i32) -> i32 = std::mem::transmute(get);
        let h = HANDLE(process as *mut _);
        let mut now = 0;
        if get(h, &mut now) == 0 && now != want && GPU_PRIORITY.load(Ordering::SeqCst) != now {
            note(&format!("prioridade na GPU estava em {now}; pedindo {want}"));
        }
        if now != want {
            let _ = set(h, want) == 0 || (want == 5 && set(h, 4) == 0);
            if get(h, &mut now) == 0 {
                GPU_PRIORITY.store(now, Ordering::SeqCst);
            }
        }
    }
}

/// A short local log, to know what happened when a clip comes out bad: %LOCALAPPDATA%\CrosshairGreenDragon\clipes-diagnostico.txt
fn note(text: &str) {
    let p = sys::local_dir().join("clipes-diagnostico.txt");
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > 100_000) {
        let _ = std::fs::rename(&p, p.with_extension("antigo.txt"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let _ = writeln!(f, "{}  {text}", sys::timestamp());
    }
}

/// Called every few seconds from the worker thread. `game`: window of the game that fills the recorded screen, if any.
/// Returns true when the capture was restarted.
pub fn heal(game: Option<isize>) -> bool {
    let running = STATE.lock().ok().and_then(|s| {
        use std::os::windows::io::AsRawHandle;
        s.buffer.as_ref().map(|b| (b.1, b.0.new_images(), b.0.child.as_raw_handle() as isize))
    });
    let Some((since, images, process)) = running else {
        // Off, or ended by itself (the game window closed): the next start uses the usual order.
        force(None);
        return false;
    };
    let path = match LAST_PATH.load(Ordering::SeqCst) {
        0 => Path_::Wgc,
        1 => Path_::Gpu,
        3 => Path_::Win,
        _ => return false,
    };
    keep_gpu_priority(process);
    let c = config();
    let fps = c["fps"].as_u64().unwrap_or(60) as f64;
    let chosen = forced();
    // Outside healing, Desktop Duplication repeats frames by itself and cannot be measured.
    let images = images.filter(|_| path != Path_::Gpu || chosen == Some(Path_::Gpu));
    // Test copy only: pretends the usual path is starving, to exercise the change of capture.
    let images = if sys::background() && path == Path_::Wgc && std::env::var("CGD_FAKE_STARVED").is_ok() { Some(5.0) } else { images };
    let step = {
        let Ok(mut h) = HEALTH.lock() else { return false };
        next_step(h.get_or_insert_with(Health::default), Instant::now(), path, images, fps, game.is_some(), chosen.is_some())
    };
    let Step::Switch(to) = step else { return false };
    let to = if encoder() == "h264_nvenc" && native_ready() { None } else { to };
    // A recording without limit is one file: it cannot change path halfway, and it shares the GPU with this buffer.
    if is_recording() {
        return false;
    }
    note(&format!("captura {path:?}: {:.0} imagens novas/s de {fps:.0}, prioridade {}; mudando para {to:?}", images.unwrap_or(0.0), GPU_PRIORITY.load(Ordering::SeqCst)));
    if let Some(h) = game {
        GAME_HWND.store(h, Ordering::SeqCst);
    }
    force(to);
    let size = output_height(&c);
    stop_buffer_keep_auto();
    let started = start_buffer_from(Some(since))["ok"].as_bool().unwrap_or(false);
    if started && output_height(&c) != size {
        // Another picture size cannot be joined to the pieces recorded before.
        let r = {
            stop_buffer_keep_auto();
            start_buffer()
        };
        return r["ok"].as_bool().unwrap_or(false);
    }
    started
}

/// Paused by "Pausar fora dos jogos" (the buffer comes back by itself; the user did not turn it off).
static PAUSED: AtomicBool = AtomicBool::new(false);

pub fn is_paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

fn stop_buffer_keep_auto() {
    let b = STATE.lock().ok().and_then(|mut s| s.buffer.take());
    if let Some((cap, _)) = b {
        cap.stop();
    }
}

pub fn list() -> Value {
    let c = config();
    let mut items: Vec<(String, String, u64, u128)> = std::fs::read_dir(c["folder"].as_str().unwrap_or("."))
        .map(|r| {
            r.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4") || x.eq_ignore_ascii_case("mkv")))
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
                    Some((e.file_name().to_string_lossy().to_string(), e.path().display().to_string(), m.len(), t))
                })
                .collect()
        })
        .unwrap_or_default();
    items.sort_by(|a, b| b.3.cmp(&a.3));
    items.truncate(30);
    json!(items.into_iter().map(|(n, f, s, t)| json!({"name":n,"file":f,"size":s,"at":t as u64})).collect::<Vec<_>>())
}

/// Whether `file` is inside the clips folder (so the UI can only reveal its own files).
pub fn inside_folder(file: &str) -> bool {
    let folder = config()["folder"].as_str().unwrap_or("").to_lowercase();
    let f = Path::new(file);
    !folder.is_empty() && f.is_absolute() && f.display().to_string().to_lowercase().starts_with(&folder) && !file.contains("..")
}

pub fn state() -> Value {
    let (running, since, recording, rec_since) = STATE
        .lock()
        .map(|s| (s.buffer.is_some(), s.buffer.as_ref().map(|b| b.1.elapsed().as_secs()), s.rec.is_some(), s.rec.as_ref().map(|r| r.1.elapsed().as_secs())))
        .unwrap_or((false, None, false, None));
    let enc = ENCODER.lock().ok().and_then(|g| g.clone());
    let capture = ["wgc", "dda", "cpu", "win", "native"].get(LAST_PATH.load(Ordering::SeqCst) as usize).copied();
    let gpu = GPU_PRIORITY.load(Ordering::SeqCst);
    json!({"installed":installed(),"running":running,"since":since,"recording":recording,"recSince":rec_since,"config":config(),"encoder":enc,
        "capture":capture,"gpuPriority":gpu,"paused":is_paused()})
}

/// Rechecks the encoder and keeps the buffer alive; called from a worker thread every few seconds.
pub fn check_alive() -> bool {
    let (mut changed, mut broken) = (false, None);
    // A recorder that is alive but has written nothing for a while is stuck (lost the screen after a display change,
    // a driver reset, a protected screen): it is stopped here, and the caller starts a fresh one.
    let stalled = STATE.lock().map(|s| s.buffer.as_ref().is_some_and(|b| b.1.elapsed() > Duration::from_secs(20))).unwrap_or(false)
        && segments().last().and_then(|s| s.1.elapsed().ok()).is_none_or(|age| age > Duration::from_secs(15));
    // PC sound: the recorded output device vanished, or Windows now plays through another one (headset plugged in or
    // out, default changed): the buffer restarts on the current default device so the clips have sound again.
    let recorded = STATE.lock().ok().and_then(|s| s.buffer.as_ref().and_then(|b| b.0.audio.as_ref().map(|a| (a.lost.load(Ordering::Relaxed), a.device.clone()))));
    let mic_gone = STATE.lock().is_ok_and(|s| s.buffer.as_ref().is_some_and(|b| b.0.mic.as_ref().is_some_and(|m| m.lost.load(Ordering::Relaxed))));
    let sound_moved = mic_gone || recorded.is_some_and(|(lost, dev)| lost || default_output_id().is_some_and(|now| now != dev));
    if let Ok(mut s) = STATE.lock() {
        if let Some((cap, _)) = s.buffer.as_mut() {
            if stalled || sound_moved || !cap.alive() {
                if let Some((cap, since)) = s.buffer.take() {
                    // Ended by itself: a screen that changed size is normal; again and again right after starting is not.
                    if cap.recorder.is_some() && !sound_moved && (stalled || cap.began.elapsed() < Duration::from_secs(60)) {
                        native_failed();
                    }
                    // Another sound device may have another format, which cannot be joined to what is there.
                    if !sound_moved {
                        note(&format!("a captura parou sozinha: {}", cap.error()));
                        if let Ok(mut b) = BROKE.lock() {
                            *b = Some((Instant::now(), since, output_height(&config())));
                        }
                    }
                    cap.stop();
                }
                changed = true;
            }
        }
        if s.rec.as_mut().is_some_and(|r| !r.0.alive()) {
            broken = s.rec.take();
            changed = true;
        }
    }
    // A recording that broke is closed properly and goes on in another file.
    if let Some((cap, since, file)) = broken {
        note(&format!("a gravação parou sozinha: {} {}", file, cap.error()));
        cap.stop_gracefully();
        if since.elapsed() > Duration::from_secs(10) {
            toggle_record();
        }
    }
    changed
}

/// Starts the buffer when a known game is running and stops it when the game closes (only if it was started this way).
pub fn auto_watch(game_exes: &[String]) -> bool {
    let c = config();
    if !c["autoStart"].as_bool().unwrap_or(false) || !installed() || game_exes.is_empty() {
        return false;
    }
    let running: Vec<String> = sys::processes().into_iter().map(|p| p.exe.to_lowercase()).collect();
    let game = running.into_iter().find(|x| game_exes.contains(x));
    let (has_buf, auto_for) = STATE.lock().map(|s| (s.buffer.is_some(), s.auto_for.clone())).unwrap_or((false, None));
    match (game, has_buf) {
        (Some(g), false) if !is_paused() => {
            let r = start_buffer();
            if r["ok"].as_bool().unwrap_or(false) {
                if let Ok(mut s) = STATE.lock() {
                    s.auto_for = Some(g);
                }
            }
            true
        }
        (None, true) if auto_for.is_some() && !keep_on() => {
            stop_buffer();
            true
        }
        _ => false,
    }
}

pub fn stop_all() {
    stop_buffer();
    let r = STATE.lock().ok().and_then(|mut s| s.rec.take());
    if let Some((cap, _, _)) = r {
        cap.stop_gracefully();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_stays_on_the_clock() {
        let mut k = Keeper::default();
        assert_eq!(k.place(48_000, 48_100, 480, 48_000), Place::default());
        // A hole becomes silence; sound that is ahead of the clock is cut instead of delaying everything after it.
        assert_eq!(k.place(48_000, 60_000, 480, 48_000), Place { silence: 12_000, ..Place::default() });
        assert_eq!(k.place(60_000, 48_000, 480, 48_000), Place { skip: 480, ..Place::default() });
        // A device clock 0.03% fast, for three hours: never more than a few ms away.
        for ppm in [300i64, -300] {
            let (mut k, mut written, mut worst) = (Keeper::default(), 0u64, 0i64);
            for block in 0..1_080_000i64 {
                let target = block * 480 - block * 480 * ppm / 1_000_000;
                worst = worst.max((target - written as i64).abs());
                let p = k.place(written, target, 480, 48_000);
                assert_eq!((p.silence, p.skip), (0, 0));
                written = (written + 480).saturating_add_signed(p.nudge as i64);
            }
            assert!(worst < 48 * 8, "{worst}");
        }
    }

    /// Real recorder over the test window (testes/sync.py runs it): not part of the normal test run.
    #[test]
    #[ignore]
    fn sync_probe() {
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        GAME_HWND.store(env("CGD_SYNC_HWND").parse().unwrap(), Ordering::SeqCst);
        let mic = env("CGD_SYNC_MIC") == "1";
        let path = match env("CGD_SYNC_PATH").as_str() {
            "wgc" => Path_::Wgc,
            "gpu" => Path_::Gpu,
            "native" => Path_::Native,
            _ => Path_::Win,
        };
        let out: Vec<String> = if env("CGD_SYNC_SEG") == "1" {
            ["-f", "segment", "-segment_time", "2", "-segment_format", "mpegts", &format!("{}.%03d.ts", env("CGD_SYNC_OUT"))].map(String::from).to_vec()
        } else {
            ["-f", "mpegts", &env("CGD_SYNC_OUT")].map(String::from).to_vec()
        };
        let cap = spawn_capture(&out, mic, path).unwrap();
        std::thread::sleep(Duration::from_secs(env("CGD_SYNC_SECS").parse().unwrap()));
        println!("err: {}", cap.error());
        cap.stop_gracefully();
    }

    #[test]
    fn ffmpeg_build_follows_the_published_list() {
        let list = |names: &[&str]| names.iter().enumerate().map(|(i, n)| format!("{:064x}  {n}\n", i + 1)).collect::<String>();
        let pick = |names: &[&str]| pick_build(&list(names)).map(|p| p.0);
        let (v81, v90, v91, v910, v100) = (
            "ffmpeg-n8.1-latest-win64-lgpl-shared-8.1.zip",
            "ffmpeg-n9.0-latest-win64-lgpl-shared-9.0.zip",
            "ffmpeg-n9.1-latest-win64-lgpl-shared-9.1.zip",
            "ffmpeg-n9.10-latest-win64-lgpl-shared-9.10.zip",
            "ffmpeg-n10.0-latest-win64-lgpl-shared-10.0.zip",
        );
        // 2026-12-22: 9.0 left the release and every new PC got "não achei a soma".
        assert_eq!(pick(&[FF_MASTER, v81, v91]).as_deref(), Some(v91));
        assert_eq!(pick(&[v91, v910, v90]).as_deref(), Some(v910));
        assert_eq!(pick(&[v100, v91, v81]).as_deref(), Some(v91), "tested major first");
        assert_eq!(pick(&[v81, FF_MASTER, v100]).as_deref(), Some(v100));
        assert_eq!(pick(&[FF_MASTER]).as_deref(), Some(FF_MASTER));
        // Never the GPL, static, ARM or Linux builds, nor a malformed line.
        assert_eq!(pick(&["ffmpeg-n9.1-latest-win64-gpl-shared-9.1.zip", "ffmpeg-n9.1-latest-win64-lgpl-9.1.zip", "ffmpeg-n9.1-latest-winarm64-lgpl-shared-9.1.zip", "ffmpeg-n9.1-latest-linux64-lgpl-shared-9.1.tar.xz"]), None);
        assert!(pick_build(&format!("abc  {v91}\n<html>Not found</html>")).is_none());
        assert_eq!(pick_build(&list(&[v81, v91])).unwrap().1, format!("{:064x}", 2));
    }

    #[test]
    fn the_clip_never_ends_in_half_a_picture() {
        let packet = |pid: u16, start: bool| {
            let mut p = [0u8; 188];
            (p[0], p[1], p[2]) = (0x47, (pid >> 8) as u8 | if start { 0x40 } else { 0 }, pid as u8);
            p
        };
        let ts = |list: &[(u16, bool)]| list.iter().flat_map(|&(p, s)| packet(p, s)).collect::<Vec<u8>>();
        // Tables, a picture in two packets, a sound, a picture cut in the middle.
        let mut b = ts(&[(0, true), (0x1000, true), (0x100, true), (0x100, false), (0x101, true), (0x100, true), (0x100, false)]);
        b.extend([0x47; 50]);
        assert_eq!(whole_pictures(&b), Some(5 * 188));
        assert_eq!(whole_pictures(&ts(&[(0, true), (0x1000, true), (0x100, true), (0x100, false)])), None);
        assert_eq!(whole_pictures(&[]), None);
    }

    #[test]
    fn our_recorder_comes_back_after_failing() {
        assert!(may_try_native(2, Some(Duration::ZERO)));
        assert!(!may_try_native(3, Some(Duration::from_secs(119))));
        assert!(may_try_native(3, Some(NATIVE_REST)));
    }

    #[test]
    fn new_images_ignore_repeats() {
        let t = Instant::now();
        let at = |s: u64, f, d| (t + Duration::from_secs(s), f, d);
        assert_eq!(new_images_per_second(&[at(0, 0, 0), at(2, 120, 0)].into()), None, "too short");
        assert_eq!(new_images_per_second(&[at(0, 600, 0), at(5, 900, 0)].into()), Some(60.0));
        // The clip of 2026-12-20: 60 frames a second in the file, 9 of them new.
        assert_eq!(new_images_per_second(&[at(0, 600, 100), at(5, 900, 355)].into()), Some(9.0));
    }

    #[test]
    fn starved_capture_tries_every_path_and_keeps_the_best() {
        let t = Instant::now();
        let mut h = Health::default();
        let go = |h: &mut Health, s: u64, p, img, game| next_step(h, t + Duration::from_secs(s), p, Some(img), 60.0, game, p != Path_::Wgc);
        assert_eq!(go(&mut h, 0, Path_::Wgc, 58.0, true), Step::Nothing);
        assert_eq!(go(&mut h, 6, Path_::Wgc, 30.0, true), Step::Nothing, "a 30 fps game is fine");
        assert_eq!(go(&mut h, 12, Path_::Wgc, 9.0, true), Step::Nothing, "one bad reading is not enough");
        assert_eq!(go(&mut h, 18, Path_::Wgc, 60.0, true), Step::Nothing);
        assert_eq!(go(&mut h, 24, Path_::Wgc, 9.0, true), Step::Nothing);
        assert_eq!(go(&mut h, 30, Path_::Wgc, 9.0, true), Step::Switch(Some(Path_::Win)));
        go(&mut h, 36, Path_::Win, 20.0, true);
        assert_eq!(go(&mut h, 42, Path_::Win, 20.0, true), Step::Switch(Some(Path_::Gpu)));
        go(&mut h, 48, Path_::Gpu, 5.0, true);
        assert_eq!(go(&mut h, 54, Path_::Gpu, 5.0, true), Step::Switch(Some(Path_::Win)), "all tried: back to the best");
        for s in [60, 66, 72, 78] {
            assert_eq!(go(&mut h, s, Path_::Win, 20.0, true), Step::Nothing, "no restart loop");
        }
        // Alt+Tab keeps it; leaving the game goes back to the whole screen, once.
        assert_eq!(go(&mut h, 84, Path_::Win, 0.0, false), Step::Nothing);
        assert_eq!(go(&mut h, 90, Path_::Win, 0.0, false), Step::Nothing);
        assert_eq!(go(&mut h, 96, Path_::Win, 0.0, false), Step::Switch(None));
        assert_eq!(go(&mut h, 102, Path_::Wgc, 0.0, false), Step::Nothing);
        // A still desktop is never "starved".
        assert!((0..20).all(|i| go(&mut h, 110 + i, Path_::Wgc, 0.0, false) == Step::Nothing));
    }

    #[test]
    fn bitrate_scales_with_quality() {
        let c = json!({"fps":60,"res":"1080","quality":"high"});
        let a = enc_args("h264_nvenc", &c, Path_::Wgc);
        if screen_height() >= 1080 {
            assert!(a.contains(&"22M".to_string()));
        }
        let c = json!({"fps":30,"res":"720","quality":"light"});
        assert!(enc_args("h264_mf", &c, Path_::Cpu).contains(&"3M".to_string()));
    }

    #[test]
    fn gpu_paths_keep_frames_on_the_card() {
        let c = json!({"fps":60,"res":"720"});
        for p in [Path_::Gpu, Path_::Wgc] {
            assert!(!video_filter(&c, p).contains("hwdownload"), "{p:?}");
            assert!(!enc_args("h264_nvenc", &c, p).contains(&"-pix_fmt".to_string()), "{p:?}");
            assert!(video_filter(&c, p).contains("colorspace=bt470bg"));
        }
        assert!(video_filter(&c, Path_::Cpu).contains("hwdownload"));
    }

    #[test]
    fn wgc_captures_at_refresh_rate_and_scales_on_the_gpu() {
        let s = screen();
        let f = video_filter(&json!({"fps":60,"res":"720"}), Path_::Wgc);
        assert!(f.starts_with("gfxcapture=hmonitor="));
        assert!(f.contains(&format!("max_framerate={}", s.hz.clamp(60, 240))));
        if s.h > 720 {
            let (w, h) = scaled_size(s, 720);
            assert!(f.contains(&format!("width={w}:height={h}:resize_mode=scale")), "{f}");
        }
        assert!(!video_filter(&json!({"fps":60,"res":"orig"}), Path_::Wgc).contains("width="));
    }

    #[test]
    fn scaled_sizes_keep_aspect_and_are_even() {
        let s = Screen { w: 3440, h: 1440, hz: 165 };
        assert_eq!(scaled_size(s, 1080), (2580, 1080));
        assert_eq!(scaled_size(s, 720), (1720, 720));
        assert_eq!(scaled_size(s, 4000), (3440, 1440));
        let s = Screen { w: 1366, h: 768, hz: 60 };
        let (w, h) = scaled_size(s, 720);
        assert!(w % 2 == 0 && h % 2 == 0 && w == 1280);
    }

    #[test]
    fn capture_path_order() {
        assert_eq!(paths_to_try("h264_nvenc"), vec![Path_::Native, Path_::Wgc, Path_::Gpu, Path_::Cpu]);
        assert_eq!(paths_to_try("h264_amf"), vec![Path_::Wgc, Path_::Gpu, Path_::Cpu]);
        assert_eq!(paths_to_try("h264_qsv"), vec![Path_::Cpu]);
        assert_eq!(paths_to_try("h264_mf"), vec![Path_::Cpu]);
    }

    #[test]
    fn ring_outlasts_a_clip() {
        for b in [15, 30, 60, 120, 180, 300] {
            assert!(segments_for(b) * 2 >= b, "{b}");
            assert!(segments_for(b) + SLACK > segments_for(b) + 4);
        }
    }

    #[test]
    fn clip_names_never_collide() {
        let d = std::env::temp_dir().join(format!("cgd-unique-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let a = unique(&d, "Clipe");
        std::fs::write(&a, b"x").unwrap();
        let b = unique(&d, "Clipe");
        assert_ne!(a, b);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn microphones_are_read_from_the_device_list() {
        let t = "[dshow @ 0001] \"Integrated Webcam\" (video)
[dshow @ 0001]   Alternative name \"@device_pnp_x\"
[dshow @ 0001] \"Microfone (HyperX Cloud)\" (audio)
[dshow @ 0001]   Alternative name \"@device_cm_y\"
[dshow @ 0001] \"Mixagem estéreo (Realtek)\" (audio)
";
        assert_eq!(parse_dshow_audio(t), vec!["Microfone (HyperX Cloud)".to_string(), "Mixagem estéreo (Realtek)".to_string()]);
        let old = "[dshow @ 0001] DirectShow video devices
[dshow @ 0001]  \"Cam\"
[dshow @ 0001] DirectShow audio devices
[dshow @ 0001]  \"Mic Old\"
";
        assert_eq!(parse_dshow_audio(old), vec!["Mic Old".to_string()]);
    }

    #[test]
    fn filter_scales_unless_original() {
        assert!(video_filter(&json!({"fps":60,"res":"1080"}), Path_::Cpu).contains("scale=-2:1080"));
        assert!(!video_filter(&json!({"fps":60,"res":"orig"}), Path_::Cpu).contains("scale"));
        assert!(!video_filter(&json!({"fps":60,"res":"orig"}), Path_::Gpu).contains("scale"));
    }
}
