//! Clips and recordings, seen from the program: settings, the folder with the videos, and the separate copy that does
//! the capture (`replay`), which only exists while it is needed.

use crate::sys;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

const FILE: &str = "clips.json";
const GB: u64 = 1 << 30;

// ---------- settings ----------

pub fn config() -> Value {
    let mut c = json!({"buffer":30,"quality":"balanced","fps":60,"res":"1080","audio":"all","mic":"","folder":"","autoStart":false,"keepOn":false,
        "hkSave":"Alt+Home","hkRec":"Alt+End","toast":true,"toastCorner":"top-right","maxGb":0,"pauseOutsideGames":false});
    if let Some(saved) = sys::load_json(FILE).as_object() {
        saved.iter().filter(|(k, _)| c.get(k.as_str()).is_some()).map(|(k, v)| (k.clone(), v.clone())).collect::<Vec<_>>().into_iter().for_each(|(k, v)| c[k] = v);
    }
    if c["folder"].as_str().is_none_or(str::is_empty) {
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
        c["folder"] = json!(Path::new(&home).join("Videos").join("Crosshair Green Dragon Clipes"));
    }
    c
}

/// Whether `v` is a valid value for setting `k`.
fn accepts(k: &str, v: &Value) -> bool {
    let text = |ok: &[&str]| v.as_str().is_some_and(|s| ok.contains(&s));
    let number = |ok: &[u64]| v.as_u64().is_some_and(|n| ok.contains(&n));
    match k {
        "buffer" => number(&[15, 30, 60, 120, 180, 300]),
        "fps" => number(&[30, 60]),
        "maxGb" => number(&[0, 10, 20, 50, 100]),
        "quality" => text(&["light", "balanced", "high"]),
        "res" => text(&["720", "1080", "1440", "orig"]),
        "audio" => text(&["all", "none"]),
        "toastCorner" => text(&["top-right", "top-left", "bottom-right", "bottom-left"]),
        "mic" => v.as_str().is_some_and(|s| s.len() < 256),
        "folder" => v.as_str().is_some_and(|s| !s.is_empty()),
        "hkSave" | "hkRec" => v.as_str().is_some_and(|s| sys::parse_hotkey(s).is_some()),
        "autoStart" | "toast" | "pauseOutsideGames" | "keepOn" => v.is_boolean(),
        _ => false,
    }
}

pub fn set_config(patch: &Value) -> Value {
    let mut c = config();
    if let Some(p) = patch.as_object() {
        p.iter().filter(|(k, v)| accepts(k, v)).for_each(|(k, v)| c[k.as_str()] = v.clone());
        sys::save_json(FILE, &c);
    }
    c
}

/// "Captura ligada" is remembered across restarts, until the user turns it off.
pub fn keep_on() -> bool {
    config()["keepOn"] == true
}
pub fn set_keep_on(on: bool) {
    set_config(&json!({"keepOn":on}));
}

fn wanted_height(c: &Value) -> Option<u32> {
    c["res"].as_str().and_then(|r| r.parse().ok())
}

/// Bits per second: by picture height and rate, never below what keeps a game readable.
fn bitrate(c: &Value, height: u32) -> u64 {
    let base = match c["quality"].as_str() {
        Some("light") => 6.0,
        Some("high") => 22.0,
        _ => 12.0,
    };
    let m: f64 = base * height as f64 / 1080.0 * c["fps"].as_f64().unwrap_or(60.0) / 60.0;
    (m.max(3.0) * 1e6) as u64
}

fn screen_height() -> u32 {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CYSCREEN};
    (unsafe { GetSystemMetrics(SM_CYSCREEN) }).max(1) as u32
}

/// Height a clip has with these settings.
fn height(c: &Value) -> u32 {
    wanted_height(c).unwrap_or(u32::MAX).min(screen_height())
}
pub fn sample_height() -> u32 {
    height(&config())
}

pub fn mics() -> Value {
    json!({"ev":"clipsMics","list":crate::replay::sound::microphones()})
}

/// A line in the diagnosis file; it is cut when it grows.
pub fn note(text: &str) {
    let path = sys::local_dir().join("clipes-diagnostico.txt");
    let _ = std::fs::create_dir_all(sys::local_dir());
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 64 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}  {text}", sys::timestamp());
    }
}

// ---------- the copy that captures ----------

type Replies = Arc<(Mutex<HashMap<String, Value>>, Condvar)>;

struct Host {
    child: Child,
    input: ChildStdin,
    replies: Replies,
    /// Settings it was started with.
    key: Value,
    height: u32,
    encoder: String,
}

impl Host {
    fn start(key: Value, seconds: u64) -> Result<Host, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = Command::new(exe).arg("--replay").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(sys::NO_WINDOW).spawn().map_err(|e| e.to_string())?;
        let input = child.stdin.take().ok_or("sem entrada")?;
        let output = child.stdout.take().ok_or("sem saída")?;
        let replies: Replies = Default::default();
        let to = replies.clone();
        std::thread::spawn(move || {
            for v in BufReader::new(output).lines().map_while(|l| l.ok()).filter_map(|l| serde_json::from_str::<Value>(&l).ok()) {
                if let Ok(mut m) = to.0.lock() {
                    m.insert(v["ev"].as_str().unwrap_or("").to_string(), v);
                }
                to.1.notify_all();
            }
            if let Ok(mut m) = to.0.lock() {
                m.insert("end".into(), Value::Null);
            }
            to.1.notify_all();
        });
        let mut h = Host { child, input, replies, height: 0, encoder: String::new(), key };
        let mut first = h.key.clone();
        first["seconds"] = json!(seconds);
        let r = h.send(&first).then(|| wait(&h.replies, "ready", Duration::from_secs(20))).flatten();
        match r {
            Some(v) if v["ok"] == true => {
                h.height = v["height"].as_u64().unwrap_or(0) as u32;
                h.encoder = v["encoder"].as_str().unwrap_or("").to_string();
                Ok(h)
            }
            r => {
                let _ = h.child.kill();
                let _ = h.child.wait();
                Err(r.and_then(|v| v["error"].as_str().map(String::from)).unwrap_or_else(|| "A captura não respondeu.".into()))
            }
        }
    }

    fn send(&mut self, v: &Value) -> bool {
        writeln!(self.input, "{v}").and_then(|_| self.input.flush()).is_ok()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Closing its input asks it to end; it finishes a recording in progress first.
    fn stop(self) {
        let Host { mut child, input, .. } = self;
        drop(input);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(8) {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn wait(r: &Replies, ev: &str, most: Duration) -> Option<Value> {
    let end = Instant::now() + most;
    let mut m = r.0.lock().ok()?;
    loop {
        if let Some(v) = m.remove(ev) {
            return Some(v);
        }
        if m.contains_key("end") {
            return None;
        }
        let left = end.checked_duration_since(Instant::now())?;
        m = r.1.wait_timeout(m, left).ok()?.0;
    }
}

#[derive(Default)]
struct State {
    host: Option<Host>,
    /// Since when the last seconds are being kept; None = that part is off.
    buffer: Option<Instant>,
    rec: Option<(Instant, String)>,
    /// Turned on by itself for this game.
    auto_for: Option<String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Turning on and off, one at a time; `STATE` itself is only held for moments, because the window asks for it.
static SWITCH: Mutex<()> = Mutex::new(());
static STARTING: AtomicBool = AtomicBool::new(false);
static PAUSED: AtomicBool = AtomicBool::new(false);
static SAVING: AtomicBool = AtomicBool::new(false);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(State::default))
}

/// Failed starts in a row, and when the last one was.
static FAILED: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));

/// How long to leave it alone after `n` failed starts in a row.
fn patience(n: u32) -> Duration {
    Duration::from_secs((5u64 << n.min(8)).min(600))
}

/// Whether it is worth turning on without being asked: after failures the tries get rarer.
fn worth_trying() -> bool {
    FAILED.lock().map_or(true, |f| f.1.is_none_or(|t| t.elapsed() >= patience(f.0)))
}

struct Flag(&'static AtomicBool);
impl Flag {
    fn take(f: &'static AtomicBool) -> Option<Flag> {
        (!f.swap(true, Ordering::SeqCst)).then_some(Flag(f))
    }
}
impl Drop for Flag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn host_key(c: &Value) -> Value {
    json!({"fps":c["fps"],"height":wanted_height(c),"bitrate":bitrate(c, height(c)),"audio":c["audio"] != "none","mic":c["mic"]})
}

/// Makes sure the copy is running with what is needed now. The caller holds `SWITCH`.
fn ensure(c: &Value, buffer: bool) -> Result<(), String> {
    let key = host_key(c);
    let seconds = if buffer { c["buffer"].as_u64().unwrap_or(30) } else { 0 };
    let old = with(|s| {
        let recording = s.rec.is_some();
        let Some(h) = &mut s.host else { return Ok(None) };
        // A recording in progress is never cut: new settings apply after it.
        if h.alive() && (recording || h.key == key) {
            h.send(&json!({"cmd":"keep","seconds":seconds}));
            return Err(());
        }
        Ok(s.host.take())
    });
    let Ok(old) = old else { return Ok(()) };
    if let Some(h) = old {
        h.stop();
    }
    let _starting = Flag::take(&STARTING);
    let h = Host::start(key, seconds)?;
    with(|s| s.host = Some(h));
    Ok(())
}

pub fn is_running() -> bool {
    STARTING.load(Ordering::SeqCst) || with(|s| s.buffer.is_some())
}
pub fn is_recording() -> bool {
    with(|s| s.rec.is_some())
}
pub fn is_paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

pub fn start_buffer() -> Value {
    let Ok(_one) = SWITCH.lock() else { return json!({"ok":false}) };
    match ensure(&config(), true) {
        Ok(()) => {
            with(|s| s.buffer.get_or_insert_with(Instant::now).elapsed());
            if let Ok(mut f) = FAILED.lock() {
                *f = (0, None);
            }
            json!({"ok":true})
        }
        Err(e) => {
            note(&format!("captura não ligou: {e}"));
            if let Ok(mut f) = FAILED.lock() {
                *f = (f.0 + 1, Some(Instant::now()));
            }
            json!({"ok":false,"error":e})
        }
    }
}

fn drop_buffer(keep_auto: bool) {
    let Ok(_one) = SWITCH.lock() else { return };
    let host = with(|s| {
        s.buffer = None;
        if !keep_auto {
            s.auto_for = None;
        }
        if s.rec.is_none() {
            return s.host.take();
        }
        if let Some(h) = &mut s.host {
            h.send(&json!({"cmd":"keep","seconds":0}));
        }
        None
    });
    if let Some(h) = host {
        h.stop();
    }
}

pub fn stop_buffer() -> Value {
    PAUSED.store(false, Ordering::SeqCst);
    drop_buffer(false);
    json!({"ok":true})
}

pub fn save_clip() -> Value {
    let Some(_saving) = Flag::take(&SAVING) else { return json!({"ok":false,"busy":true,"error":"Ainda salvando o clipe anterior."}) };
    let c = config();
    let folder = PathBuf::from(c["folder"].as_str().unwrap_or("."));
    let _ = std::fs::create_dir_all(&folder);
    let file = unique(&folder, "Clipe");
    let sent = with(|s| {
        s.buffer?;
        let h = s.host.as_mut()?;
        h.replies.0.lock().ok()?.remove("saved");
        h.send(&json!({"cmd":"save","file":file,"seconds":c["buffer"]})).then(|| (h.replies.clone(), h.height))
    });
    let Some((replies, height)) = sent else { return json!({"ok":false,"error":"A captura está desligada."}) };
    match wait(&replies, "saved", Duration::from_secs(120)) {
        Some(v) if v["ok"] == true => {
            let pruned = prune(&folder, c["maxGb"].as_u64().unwrap_or(0), &file);
            json!({"ok":true,"file":file,"seconds":v["seconds"],"height":height,"fps":c["fps"],"lowDiskGb":low_disk(&folder),"pruned":pruned})
        }
        v => json!({"ok":false,"error":v.and_then(|v| v["error"].as_str().map(String::from)).unwrap_or_else(|| "A captura parou ao salvar o clipe.".into())}),
    }
}

pub fn toggle_record() -> Value {
    if is_recording() { stop_record() } else { start_record() }
}

fn start_record() -> Value {
    let Ok(_one) = SWITCH.lock() else { return json!({"ok":false}) };
    let c = config();
    let buffer = with(|s| s.buffer.is_some());
    let fail = |e: String| {
        note(&format!("gravação não iniciou: {e}"));
        json!({"ok":false,"recording":false,"error":e})
    };
    if let Err(e) = ensure(&c, buffer) {
        return fail(e);
    }
    let folder = PathBuf::from(c["folder"].as_str().unwrap_or("."));
    let _ = std::fs::create_dir_all(&folder);
    let file = unique(&folder, "Gravação");
    let ok = with(|s| {
        let ok = s.host.as_mut().is_some_and(|h| h.send(&json!({"cmd":"rec","file":file})));
        s.rec = ok.then(|| (Instant::now(), file.display().to_string()));
        ok
    });
    if !ok {
        return fail("A captura parou.".into());
    }
    json!({"ok":true,"recording":true,"file":file,"lowDiskGb":low_disk(&folder),"hkRec":c["hkRec"]})
}

fn stop_record() -> Value {
    let Some((began, file)) = with(|s| s.rec.take()) else { return json!({"ok":false,"recording":false}) };
    let replies = with(|s| s.host.as_mut().and_then(|h| h.send(&json!({"cmd":"recstop"})).then(|| h.replies.clone())));
    let r = replies.and_then(|r| wait(&r, "recorded", Duration::from_secs(60)));
    if with(|s| s.buffer.is_some()) {
        // Settings changed during the recording apply now.
        start_buffer();
    } else {
        drop_buffer(true);
    }
    match r {
        Some(v) if v["ok"] == false => json!({"ok":false,"recording":false,"error":v["error"]}),
        r => {
            let c = config();
            let pruned = prune(Path::new(c["folder"].as_str().unwrap_or(".")), c["maxGb"].as_u64().unwrap_or(0), Path::new(&file));
            let secs = r.and_then(|v| v["seconds"].as_f64()).unwrap_or(began.elapsed().as_secs_f64());
            json!({"ok":true,"recording":false,"file":file,"seconds":secs.round() as u64,"pruned":pruned})
        }
    }
}

// ---------- on its own ----------

/// Brings the capture back if its copy ended (called every few seconds). True when something changed.
pub fn check_alive() -> bool {
    let gone = with(|s| {
        if (s.buffer.is_none() && s.rec.is_none()) || s.host.as_mut().is_some_and(Host::alive) {
            return None;
        }
        s.host = None;
        Some((s.buffer.take().is_some(), s.rec.take().is_some()))
    });
    let Some((buffer, rec)) = gone else { return false };
    if STARTING.load(Ordering::SeqCst) {
        return false;
    }
    note("a captura parou sozinha e foi religada");
    if buffer {
        start_buffer();
    }
    if rec {
        // What was recorded so far is a complete file; it goes on in another one.
        start_record();
    }
    true
}

/// Turns it back on when the user left it on and it is off for some other reason.
pub fn resume() -> bool {
    keep_on() && !is_running() && !is_paused() && worth_trying() && start_buffer()["ok"] == true
}

/// "Pausar fora dos jogos" is on and nothing stands in the way.
pub fn can_pause() -> bool {
    config()["pauseOutsideGames"] == true && !is_recording()
}

/// Pauses away from games and comes back when one is in front.
pub fn game_focus(in_game: bool) -> bool {
    if in_game {
        return PAUSED.swap(false, Ordering::SeqCst) && start_buffer()["ok"] == true;
    }
    if !can_pause() || !is_running() || PAUSED.swap(true, Ordering::SeqCst) {
        return false;
    }
    drop_buffer(true);
    true
}

/// Turns on when a known game opens and off when it closes, if it was turned on this way.
pub fn auto_watch(games: &[String]) -> bool {
    if games.is_empty() || config()["autoStart"] != true {
        return false;
    }
    let game = sys::processes().into_iter().map(|p| p.exe.to_lowercase()).find(|x| games.contains(x));
    let (on, auto) = with(|s| (s.buffer.is_some(), s.auto_for.is_some()));
    match game {
        Some(g) if !on && !is_paused() && worth_trying() => {
            if start_buffer()["ok"] == true {
                with(|s| s.auto_for = Some(g));
            }
            true
        }
        None if on && auto && !keep_on() => {
            stop_buffer();
            true
        }
        _ => false,
    }
}

pub fn stop_all() {
    if is_recording() {
        stop_record();
    }
    stop_buffer();
}

// ---------- the folder ----------

/// "<prefix> <date time>.mp4", numbered when there is already one from the same second.
fn unique(folder: &Path, prefix: &str) -> PathBuf {
    let name = format!("{prefix} {}", sys::timestamp());
    (1..).map(|n| folder.join(if n == 1 { format!("{name}.mp4") } else { format!("{name} ({n}).mp4") })).find(|p| !p.exists()).unwrap()
}

/// Free space in GB, only when it is running out (under 2 GB).
fn low_disk(folder: &Path) -> Option<f64> {
    sys::free_bytes(folder).filter(|b| *b < 2 * GB).map(|b| (b as f64 / GB as f64 * 10.0).round() / 10.0)
}

struct Video {
    path: PathBuf,
    name: String,
    size: u64,
    at: SystemTime,
}

fn videos(folder: &Path) -> Vec<Video> {
    let mut v: Vec<Video> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let (path, m) = (e.path(), e.metadata().ok()?);
            let kind = path.extension()?.to_string_lossy().to_lowercase();
            (m.is_file() && (kind == "mp4" || kind == "mkv")).then(|| Some(Video { name: e.file_name().to_string_lossy().into(), size: m.len(), at: m.modified().ok()?, path })).flatten()
        })
        .collect();
    v.sort_by_key(|x| std::cmp::Reverse(x.at));
    v
}

/// Which of the program's own videos (newest first) must go for the rest to fit in `limit`.
fn too_much(v: &[Video], limit: u64, keep: &Path) -> Vec<PathBuf> {
    let own: Vec<&Video> = v.iter().filter(|x| x.name.starts_with("Clipe ") || x.name.starts_with("Gravação ")).collect();
    let mut total: u64 = own.iter().map(|x| x.size).sum();
    let mut out = vec![];
    for x in own.iter().rev().filter(|x| x.path != keep) {
        if total <= limit {
            break;
        }
        total -= x.size;
        out.push(x.path.clone());
    }
    out
}

/// Sends the oldest to the Recycle Bin until the folder is under the limit (0 = none). Never the one just saved.
fn prune(folder: &Path, max_gb: u64, keep: &Path) -> usize {
    if max_gb == 0 {
        return 0;
    }
    let out = too_much(&videos(folder), max_gb * GB, keep);
    if !out.is_empty() && sys::recycle(&out) { out.len() } else { 0 }
}

pub fn list() -> Value {
    let c = config();
    let ms = |t: SystemTime| t.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    json!(videos(Path::new(c["folder"].as_str().unwrap_or("."))).iter().take(30).map(|v| json!({"name":v.name,"file":v.path,"size":v.size,"at":ms(v.at)})).collect::<Vec<_>>())
}

/// Whether the window may open this file: only inside the clips folder.
pub fn inside_folder(file: &str) -> bool {
    let folder = config()["folder"].as_str().unwrap_or("").to_lowercase();
    !folder.is_empty() && Path::new(file).is_absolute() && !file.contains("..") && Path::new(&file.to_lowercase()).starts_with(&folder)
}

pub fn state() -> Value {
    let mut v = with(|s| {
        json!({"running":s.buffer.is_some(),"since":s.buffer.map(|b| b.elapsed().as_secs()),"recording":s.rec.is_some(),"recSince":s.rec.as_ref().map(|r| r.0.elapsed().as_secs()),
            "encoder":s.host.as_ref().map(|h| h.encoder.clone())})
    });
    v["config"] = config();
    v["paused"] = json!(is_paused());
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_values_are_kept() {
        assert!(accepts("buffer", &json!(120)) && !accepts("buffer", &json!(121)));
        assert!(accepts("res", &json!("orig")) && !accepts("res", &json!(1080)));
        assert!(accepts("mic", &json!("")) && !accepts("folder", &json!("")));
        assert!(!accepts("gpuMode", &json!("max")) && !accepts("whatever", &json!(1)));
    }

    #[test]
    fn rates_follow_quality_and_size() {
        let c = json!({"quality":"high","fps":60});
        assert_eq!(bitrate(&c, 1440) / 1_000_000, 29);
        assert_eq!(bitrate(&json!({"quality":"light","fps":30}), 720), 3_000_000);
    }

    #[test]
    fn oldest_own_videos_go_first() {
        let v = |name: &str, size| Video { path: PathBuf::from(name), name: name.into(), size, at: SystemTime::now() };
        let all = [v("Clipe 3.mp4", 10), v("Gravação 2.mp4", 10), v("férias.mp4", 99), v("Clipe 1.mp4", 10)];
        assert_eq!(too_much(&all, 20, Path::new("x")), vec![PathBuf::from("Clipe 1.mp4")]);
        assert_eq!(too_much(&all, 0, Path::new("Clipe 3.mp4")).len(), 2);
        assert!(too_much(&all, 30, Path::new("x")).is_empty());
    }

    #[test]
    fn failed_starts_are_tried_less_and_less() {
        assert_eq!([1, 2, 5, 9, 100].map(|n| patience(n).as_secs()), [10, 20, 160, 600, 600]);
    }

    #[test]
    fn names_never_collide() {
        let d = std::env::temp_dir().join(format!("cgd-names-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let a = unique(&d, "Clipe");
        std::fs::write(&a, b"x").unwrap();
        assert_ne!(a, unique(&d, "Clipe"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
