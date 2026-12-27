//! Clips and recordings: the screen, compressed by the graphics card, with the sound of the PC. Runs as a separate copy
//! of the program that exists only while the capture is on, so with it off nothing is left running, and trouble in the
//! video driver never touches the crosshair.
//!
//! screen (Desktop Duplication) → paint (compute queue) → encode (the card's video circuit) → store (last minutes)
//! and from the store, both clips and recordings. Everything is part of Windows; nothing is downloaded.

mod encode;
mod h264;
mod media;
mod mp4;
mod nv;
mod paint;
mod paint11;
mod screen;
pub mod sound;
mod store;

use encode::{Encoder, Settings};
use mp4::{Recording, Sample};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering::*};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use paint::{Brush, Picture};
use store::{Packet, Store};
use windows::core::{w, Result, PCSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::Threading::*;

/// The clock, in units of 100 ns (the unit the sound's times come in).
pub fn now() -> i64 {
    static HZ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    unsafe {
        let hz = *HZ.get_or_init(|| {
            let mut f = 0;
            let _ = QueryPerformanceFrequency(&mut f);
            f.max(1)
        });
        let mut t = 0;
        let _ = QueryPerformanceCounter(&mut t);
        (t as i128 * 10_000_000 / hz as i128) as i64
    }
}

/// One line in the diagnosis file, which the program keeps small.
pub fn note(text: &str) {
    crate::clips::note(text);
}

/// Pictures waiting for the encoder at most; what a short hiccup of the card needs, without holding much memory.
const SURFACES: usize = 5;
/// Kept even when only recording: what the recording has not written yet.
const LEAST_SECONDS: i64 = 12;
/// Time units per picture slot in the files.
const UNITS: u32 = 1000;

struct Shared {
    zero: i64,
    fps: i64,
    /// Seconds to keep.
    keep: AtomicI64,
    store: Mutex<Store>,
    format: Mutex<mp4::Format>,
    /// Last slot that went through the encoder, or was skipped because nothing changed.
    done: AtomicI64,
    stop: AtomicBool,
    /// The headers in `format` are the ones the encoder really used.
    described: AtomicBool,
    pictures: AtomicU64,
    late: AtomicU64,
}

impl Shared {
    fn slot(&self, t: i64) -> i64 {
        (t - self.zero) * self.fps / 10_000_000
    }
    fn start_of(&self, slot: i64) -> i64 {
        self.zero + slot * 10_000_000 / self.fps
    }
    fn audio_at(&self, slot: i64) -> i64 {
        slot * mp4::AUDIO_RATE as i64 / self.fps
    }
}

fn seconds_kept(c: &Value) -> i64 {
    c["seconds"].as_i64().unwrap_or(30).max(LEAST_SECONDS) + 2
}

fn say(v: Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

/// How much the card's scheduler favours this process: 5 = realtime, 4 = high. Without it a game that fills the card
/// leaves the capture waiting for up to a second at a time (measured 27/12/2026).
fn favour(class: i32) -> i32 {
    unsafe {
        let Ok(g) = LoadLibraryW(w!("gdi32.dll")) else { return -1 };
        let find = |n: &'static [u8]| GetProcAddress(g, PCSTR(n.as_ptr()));
        let (Some(set), Some(get)) = (find(b"D3DKMTSetProcessSchedulingPriorityClass\0"), find(b"D3DKMTGetProcessSchedulingPriorityClass\0")) else { return -1 };
        let set: extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(set);
        let get: extern "system" fn(HANDLE, *mut i32) -> i32 = std::mem::transmute(get);
        for c in (class.min(4)..=class).rev() {
            if set(GetCurrentProcess(), c) == 0 {
                break;
            }
        }
        let mut c = -1;
        get(GetCurrentProcess(), &mut c);
        c
    }
}

/// Size of the video: the wanted height with the shape of the screen, in even numbers, within what H.264 takes.
pub fn video_size(sw: u32, sh: u32, height: Option<u32>) -> (u32, u32) {
    let k = height.map_or(1.0, |h| h as f64 / sh as f64).min(1.0).min(4096.0 / sw.max(sh) as f64);
    let even = |v: u32| ((v as f64 * k / 2.0).round() as u32 * 2).max(2);
    if k == 1.0 { (sw & !1, sh & !1) } else { (even(sw), even(sh)) }
}

/// The part of Windows with the AAC encoder and the drivers' video encoders; the "N" editions come without it.
fn has_media_foundation() -> bool {
    unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_ok() }
}

pub fn host_main() -> i32 {
    let mut lines = std::io::stdin().lock().lines();
    let Some(cfg) = lines.next().and_then(|l| l.ok()).and_then(|l| serde_json::from_str::<Value>(&l).ok()) else { return 2 };
    favour(cfg["class"].as_i64().unwrap_or(5) as i32);
    let fps = cfg["fps"].as_i64().unwrap_or(60).clamp(10, 120);
    let path = std::env::temp_dir().join(format!("cgd-replay-{}.tmp", std::process::id()));
    let store = match Store::create(&path) {
        Ok(s) => s,
        Err(e) => {
            say(json!({"ev":"ready","ok":false,"error":format!("Sem espaço para guardar os últimos segundos: {e}")}));
            return 1;
        }
    };
    let mut sound = (cfg["audio"].as_bool().unwrap_or(true), cfg["mic"].as_str().unwrap_or("").to_string());
    let media_foundation = has_media_foundation();
    if !media_foundation {
        note("Windows sem o Media Foundation (edição N): o vídeo sai sem som. O Media Feature Pack da Microsoft resolve.");
        sound = (false, String::new());
    }
    let shared = Arc::new(Shared {
        zero: now(),
        fps,
        keep: AtomicI64::new(seconds_kept(&cfg)),
        store: Mutex::new(store),
        format: Mutex::new(mp4::Format { scale: fps as u32 * UNITS, aac: if sound.0 || !sound.1.is_empty() { sound::CONFIG.to_vec() } else { vec![] }, ..Default::default() }),
        done: AtomicI64::new(-1),
        stop: AtomicBool::new(false),
        described: AtomicBool::new(false),
        pictures: AtomicU64::new(0),
        late: AtomicU64::new(0),
    });
    let (tx, rx) = sync_channel::<std::result::Result<Value, String>>(1);
    let video = {
        let s = shared.clone();
        let want = Want { height: cfg["height"].as_u64().map(|h| h as u32), bitrate: cfg["bitrate"].as_u64().unwrap_or(12_000_000), media: cfg["engine"] == "media", nvidia: cfg["engine"] != "direct", media_foundation };
        std::thread::spawn(move || keep_filming(&s, &want, tx))
    };
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(v)) => say(v),
        Ok(Err(e)) => {
            say(json!({"ev":"ready","ok":false,"error":e}));
            return 1;
        }
        Err(_) => {
            say(json!({"ev":"ready","ok":false,"error":"A placa de vídeo não respondeu."}));
            return 1;
        }
    }
    let s = shared.clone();
    let ears = sound::Sound::start(shared.zero, sound.0, sound.1, move |at, b| {
        if let Ok(mut st) = s.store.lock() {
            let _ = st.push_audio(at, b);
        }
    });
    let mut recording: Option<(Arc<AtomicI64>, std::thread::JoinHandle<std::io::Result<f64>>)> = None;
    let stop_recording = |r: &mut Option<(Arc<AtomicI64>, std::thread::JoinHandle<std::io::Result<f64>>)>| {
        if let Some((end, t)) = r.take() {
            end.store(now(), SeqCst);
            say(match t.join() {
                Ok(Ok(secs)) => json!({"ev":"recorded","ok":true,"seconds":secs}),
                Ok(Err(e)) => json!({"ev":"recorded","ok":false,"error":format!("A gravação não pôde ser concluída: {e}")}),
                Err(_) => json!({"ev":"recorded","ok":false,"error":"A gravação parou sozinha."}),
            });
        }
    };
    // Ends when the program closes its side, also if it was killed.
    for l in lines.map_while(|l| l.ok()) {
        let Ok(c) = serde_json::from_str::<Value>(&l) else { continue };
        let file = PathBuf::from(c["file"].as_str().unwrap_or(""));
        match c["cmd"].as_str().unwrap_or("") {
            "save" => {
                let (s, at, secs) = (shared.clone(), now(), c["seconds"].as_i64().unwrap_or(30));
                std::thread::spawn(move || {
                    say(match save(&s, &file, at, secs) {
                        Ok(n) => json!({"ev":"saved","ok":true,"seconds":n}),
                        Err(e) => {
                            let _ = std::fs::remove_file(&file);
                            json!({"ev":"saved","ok":false,"error":e})
                        }
                    });
                });
            }
            "rec" if recording.is_none() => {
                let end = Arc::new(AtomicI64::new(i64::MAX));
                let (s, e, at) = (shared.clone(), end.clone(), now());
                recording = Some((end, std::thread::spawn(move || record(&s, &file, at, &e))));
                say(json!({"ev":"recording","ok":true}));
            }
            "keep" => shared.keep.store(seconds_kept(&c), Relaxed),
            "recstop" => stop_recording(&mut recording),
            "stats" => {
                let st = shared.store.lock().map(|s| s.video.back().map_or(0, |b| b.time - s.video[0].time)).unwrap_or(0);
                say(json!({"ev":"stats","pictures":shared.pictures.load(Relaxed),"late":shared.late.load(Relaxed),"kept":st as f64 / fps as f64,
                    "recording":recording.as_ref().is_some_and(|r| !r.1.is_finished())}));
            }
            _ => {}
        }
    }
    stop_recording(&mut recording);
    shared.stop.store(true, SeqCst);
    drop(ears);
    let _ = video.join();
    0
}

// ---------- pictures ----------

struct Want {
    /// Of the video; None = the screen's.
    height: Option<u32>,
    bitrate: u64,
    media: bool,
    nvidia: bool,
    media_foundation: bool,
}

struct Job {
    slot: i64,
    surface: usize,
    painted: u64,
}

/// Films until told to stop. A driver that restarts, or a card that hiccups, starts the pipeline over without losing
/// what is already kept.
fn keep_filming(s: &Arc<Shared>, want: &Want, first: SyncSender<std::result::Result<Value, String>>) {
    let mut first = Some(first);
    let (mut size, mut fails, mut since, mut other) = (None, 0, Instant::now(), false);
    while !s.stop.load(Relaxed) {
        let r = film(s, want, other, &mut size, &mut first);
        let Err(e) = r else { return };
        note(&format!("captura recomeçando: {e}"));
        if let Some(f) = first.take() {
            let _ = f.send(Err(if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_UNSUPPORTED { "Esta placa de vídeo não tem um codificador de vídeo compatível, ou o driver é antigo. Atualize o driver da placa.".into() } else { format!("A captura não iniciou: {}", e.message()) }));
            return;
        }
        // An encoder that opens but does not work: the other way next time.
        other ^= since.elapsed() < Duration::from_secs(10);
        fails = if since.elapsed() > Duration::from_secs(60) { 1 } else { fails + 1 };
        since = Instant::now();
        if fails > 5 {
            // The program sees this copy end and decides what to do.
            std::process::exit(3);
        }
        (0..10).take_while(|_| !s.stop.load(Relaxed)).for_each(|_| std::thread::sleep(Duration::from_millis(100)));
    }
}

/// Sleeps to a point of the clock without keeping the processor awake.
struct Timer(HANDLE);
impl Timer {
    fn new() -> Result<Timer> {
        unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).map(Timer) }
    }
    fn until(&self, t: i64) {
        let left = t - now();
        if left > 1000 {
            unsafe {
                if SetWaitableTimer(self.0, &-left, 0, None, None, false).is_ok() {
                    WaitForSingleObject(self.0, 1000);
                }
            }
        }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn film(s: &Arc<Shared>, want: &Want, other: bool, size: &mut Option<(u32, u32)>, first: &mut Option<SyncSender<std::result::Result<Value, String>>>) -> Result<()> {
    let (adapter, output, desc) = screen::main_output()?;
    // Straight into NVIDIA's encoder, at normal priority: the game goes first. Anything else keeps the way below.
    static UNFIT: AtomicBool = AtomicBool::new(false);
    if want.nvidia && !want.media && !other && !UNFIT.load(Relaxed) {
        let began = Instant::now();
        favour(2);
        match nv::film(s, want, &adapter, &desc, size, first) {
            Ok(()) => return Ok(()),
            Err(e) => {
                note(&format!("NVIDIA direto: {e}"));
                favour(5);
                if began.elapsed() > Duration::from_secs(10) {
                    return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DRIVER_INTERNAL_ERROR.into());
                }
                UNFIT.store(true, Relaxed);
            }
        }
    }
    if let Ok(mut f) = s.format.lock() {
        f.colour = [0; 3];
    }
    let mut scr = screen::Screen::open(&adapter, &output)?;
    let (w, h) = *size.get_or_insert_with(|| video_size(scr.width, scr.height, want.height));
    let dev = paint::device(&adapter).ok();
    let mut encoder: Box<dyn Encoder> = encode::best(dev.as_ref(), &scr, &adapter, &Settings { width: w, height: h, fps: s.fps as u32, bitrate: want.bitrate, media: want.media, media_foundation: want.media_foundation }, other)?;
    let surfaces: Vec<Picture> = (0..SURFACES).map(|_| encoder.surface(w, h)).collect::<Result<_>>()?;
    let mut painter = match (&surfaces[0], &dev) {
        (Picture::Twelve(_), Some(d)) => Brush::Twelve(paint::Painter::new(d, &scr, w, h)?),
        _ => Brush::Eleven(paint11::Painter11::new(&scr, w, h)?),
    };
    let users: Arc<Vec<AtomicU32>> = Arc::new((0..SURFACES).map(|_| AtomicU32::new(0)).collect());
    if let Ok(mut f) = s.format.lock() {
        let (sps, pps) = encoder.headers();
        (f.width, f.height, f.sps, f.pps) = (w, h, sps, pps);
    }
    if let Some(f) = first.take() {
        let _ = f.send(Ok(json!({"ev":"ready","ok":true,"width":w,"height":h,"encoder":encoder.name()})));
    }
    let (tx, rx) = sync_channel::<Job>(SURFACES * 2);
    let failed = Arc::new(Mutex::new(None));
    let press = {
        let (s, surfaces, users, failed) = (s.clone(), surfaces.clone(), users.clone(), failed.clone());
        let painted = match (&painter, &dev) {
            (Brush::Twelve(p), Some(d)) => {
                let mut f = paint::Fence::new(d)?;
                f.fence = p.fence.fence.clone();
                Some(f)
            }
            _ => None,
        };
        std::thread::spawn(move || {
            if let Err(e) = compress(&s, encoder.as_mut(), &rx, &surfaces, &users, painted.as_ref()) {
                *failed.lock().unwrap() = Some(e);
            }
        })
    };
    let r = pace(s, &mut scr, &mut painter, &surfaces, &users, &tx, &failed);
    drop(tx);
    let _ = press.join();
    let inner = failed.lock().unwrap().take();
    inner.map_or(r, Err)
}

/// Takes a picture for every slot of the video, at a steady beat.
fn pace(s: &Shared, scr: &mut screen::Screen, painter: &mut Brush, surfaces: &[Picture], users: &[AtomicU32], tx: &SyncSender<Job>, failed: &Mutex<Option<windows::core::Error>>) -> Result<()> {
    let mut task = 0;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task) };
    let timer = Timer::new()?;
    let slot_ms = (1000 / s.fps) as u32;
    let half = s.fps / 2;
    let mut slot = s.slot(now()) + 1;
    // The surface with the newest picture, kept to repeat it while the screen stands still.
    let mut newest: Option<usize> = None;
    let (mut last_sent, mut still) = (i64::MIN / 2, 0u32);
    // For the diagnosis: whatever kept a picture waiting.
    let (mut reopened, mut said) = (0, 0);
    let result = loop {
        if s.stop.load(Relaxed) {
            break Ok(());
        }
        if failed.lock().unwrap().is_some() {
            break Ok(());
        }
        timer.until(s.start_of(slot));
        let held = Instant::now();
        slot = slot.max(s.slot(now()));
        let Some(free) = (0..surfaces.len()).find(|i| users[*i].load(Acquire) == 0) else {
            s.late.fetch_add(1, Relaxed);
            slot += 1;
            continue;
        };
        // The picture held is still being read until this is reached.
        if !painter.finished() {
            break Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_HUNG.into());
        }
        // On a screen that stands still there is no need to look 60 times a second: Windows wakes this up on a change.
        let patience = if still > 20 { 250 } else { slot_ms / 2 };
        match scr.next(patience) {
            screen::Next::Frame(f) => {
                still = 0;
                let painted = match painter.paint(scr, &f.texture, &surfaces[free]) {
                    Ok(v) => v,
                    Err(e) => break Err(e),
                };
                if let Some(n) = newest.replace(free) {
                    users[n].fetch_sub(1, AcqRel);
                }
                users[free].fetch_add(2, AcqRel); // one for the encoder, one for `newest`
                slot = slot.max(s.slot(now()));
                if tx.send(Job { slot, surface: free, painted }).is_err() {
                    break Ok(());
                }
                last_sent = slot;
            }
            screen::Next::Same => {
                still = still.saturating_add(1);
                slot = slot.max(s.slot(now()));
                match newest {
                    Some(n) if slot - last_sent >= half => {
                        users[n].fetch_add(1, AcqRel);
                        if tx.send(Job { slot, surface: n, painted: painter.last() }).is_err() {
                            break Ok(());
                        }
                        last_sent = slot;
                    }
                    _ => {}
                }
            }
            screen::Next::Lost => {
                painter.forget();
                let e = painter.removed();
                if e.is_err() {
                    break e;
                }
                // Usually ready again at once (a game took over the screen); long waits are a protected screen.
                let began = Instant::now();
                while scr.reopen().is_err() && !s.stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(if began.elapsed() < Duration::from_secs(3) { 15 } else { 250 }));
                }
                reopened += 1;
                still = 0;
            }
        }
        if held.elapsed() > Duration::from_millis(300 + patience as u64) && said < 20 {
            said += 1;
            note(&format!("captura presa por {} ms (tela reaberta {reopened}x)", held.elapsed().as_millis()));
        }
        slot += 1;
    };
    if let Ok(m) = mmcss {
        let _ = unsafe { AvRevertMmThreadCharacteristics(m) };
    }
    result
}

fn compress(s: &Shared, enc: &mut dyn Encoder, rx: &Receiver<Job>, surfaces: &[Picture], users: &[AtomicU32], painted: Option<&paint::Fence>) -> Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let (mut last_key, mut since_key) = (i64::MIN / 2, 0);
    let mut known = (vec![], vec![]);
    for j in rx {
        if painted.is_some_and(|f| !f.wait(j.painted, 3000)) {
            return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_HUNG.into());
        }
        let key = j.slot - last_key >= s.fps || since_key >= 200;
        let mut full = false;
        let r = enc.encode(&surfaces[j.surface], j.slot, key, &mut |slot, key, data| {
            let Ok(mut st) = s.store.lock() else { return };
            full |= st.push_video(slot, key, data).is_err();
            let from = slot - s.keep.load(Relaxed) * s.fps;
            st.trim(from, s.audio_at(from) - mp4::AUDIO_RATE as i64 * 2);
            s.pictures.fetch_add(1, Relaxed);
            s.done.store(slot, Release);
        });
        users[j.surface].fetch_sub(1, AcqRel);
        r?;
        if full {
            note("sem espaço em disco para guardar os últimos segundos");
            return Err(E_OUTOFMEMORY.into());
        }
        since_key += 1;
        if key {
            (last_key, since_key) = (j.slot, 0);
        }
        // Kept up to date: some drivers announce one header and record with another, and the video would open black.
        let headers = enc.headers();
        if headers != known && !headers.0.is_empty() && !headers.1.is_empty() {
            if let Ok(mut f) = s.format.lock() {
                (f.sps, f.pps) = headers.clone();
            }
            known = headers;
        }
        if s.pictures.load(Relaxed) > 0 && !known.0.is_empty() {
            s.described.store(true, Release);
        }
    }
    Ok(())
}

// ---------- files ----------

fn samples(s: &Shared, v: &[Packet], end: i64) -> Vec<Sample> {
    let _ = s;
    v.iter().enumerate().map(|(i, p)| Sample { size: p.size, dur: (v.get(i + 1).map_or(end, |n| n.time) - p.time).max(1) as u32 * UNITS, key: p.key }).collect()
}

/// Sound that plays with the pictures from slot `from` up to `to`: starts at the block nearest to the first picture.
fn sound_of(s: &Shared, a: impl Iterator<Item = Packet>, from: i64, to: i64) -> Vec<Packet> {
    let half = mp4::AAC_FRAME as i64 / 2;
    let (from, to) = (s.audio_at(from) - half, s.audio_at(to));
    a.filter(|p| p.time >= from && p.time < to).collect()
}

/// Waits for what happened until `at` to arrive (the sound takes about a third of a second).
fn settle(s: &Shared, at: i64) -> i64 {
    let end = s.slot(at);
    let sound = s.audio_at(end) - mp4::AAC_FRAME as i64;
    let started = Instant::now();
    let has_sound = s.format.lock().is_ok_and(|f| !f.aac.is_empty());
    while started.elapsed() < Duration::from_millis(900) {
        let sound_ok = !has_sound || s.store.lock().is_ok_and(|st| st.audio.back().is_some_and(|p| p.time >= sound));
        if sound_ok && (s.done.load(Acquire) >= end || started.elapsed() > Duration::from_millis(300)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    end
}

fn save(s: &Shared, file: &Path, at: i64, seconds: i64) -> std::result::Result<i64, String> {
    let end = settle(s, at) + 1;
    let (video, audio, reader) = {
        let st = s.store.lock().map_err(|_| "Erro interno.")?;
        let want = end - seconds * s.fps;
        let first = st.video.iter().take_while(|p| p.time < end).enumerate().filter(|(_, p)| p.key).take_while(|(i, p)| *i == 0 || p.time <= want).last().map(|x| x.0);
        let Some(first) = first else { return Err("Ainda não há imagem gravada. Espere alguns segundos.".into()) };
        let video: Vec<Packet> = st.video.iter().skip(first).take_while(|p| p.time < end).cloned().collect();
        let audio = sound_of(s, st.audio.iter().cloned(), video[0].time, end);
        (video, audio, st.reader())
    };
    let format = s.format.lock().map_err(|_| "Erro interno.")?.clone();
    let vs = samples(s, &video, end);
    let aus: Vec<Sample> = audio.iter().map(|p| Sample { size: p.size, dur: mp4::AAC_FRAME, key: true }).collect();
    let order = mp4::interleave(&format, &vs, &aus);
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(file)?;
        f.write_all(&mp4::clip_header(&format, &vs, &aus, &order))?;
        let mut b = Vec::with_capacity(2 << 20);
        for &(is_video, first, n) in &order {
            for p in &if is_video { &video } else { &audio }[first..first + n] {
                reader.read(p, &mut b)?;
                if b.len() > 1 << 20 {
                    f.write_all(&b)?;
                    b.clear();
                }
            }
        }
        f.write_all(&b)
    };
    write().map_err(|e| format!("Falha ao salvar o clipe. {e}"))?;
    Ok(((end - video[0].time) as f64 / s.fps as f64).round() as i64)
}

/// Writes a recording from the store as it grows, a group of pictures at a time, until `end`.
fn record(s: &Shared, file: &Path, at: i64, end: &AtomicI64) -> std::io::Result<f64> {
    let fail = || std::io::Error::other("interno");
    let began = Instant::now();
    while !s.described.load(Acquire) && began.elapsed() < Duration::from_secs(5) && end.load(SeqCst) == i64::MAX {
        std::thread::sleep(Duration::from_millis(20));
    }
    let format = s.format.lock().map_err(|_| fail())?.clone();
    let mut out = Recording::create(file, format)?;
    let reader = s.store.lock().map_err(|_| fail())?.reader();
    let begin = s.slot(at);
    let mut next: Option<i64> = None; // slot of the next picture to write
    let mut heard = i64::MIN;
    loop {
        let stopped = end.load(SeqCst);
        let last = (stopped != i64::MAX).then(|| settle(s, stopped) + 1);
        let (video, audio, upto) = {
            let st = s.store.lock().map_err(|_| fail())?;
            // Starts at the last key picture before the button was pressed.
            let from = next.or_else(|| st.video.iter().rfind(|p| p.key && p.time <= begin).or_else(|| st.video.iter().find(|p| p.key)).map(|p| p.time));
            let Some(from) = from else {
                drop(st);
                if last.is_some() {
                    return Err(std::io::Error::other("sem imagem"));
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let upto = last.or_else(|| {
                // Up to the last key picture whose sound has already arrived.
                let ready = st.audio.back().map_or(i64::MAX, |a| a.time);
                let quiet = s.format.lock().is_ok_and(|f| f.aac.is_empty());
                st.video.iter().rev().find(|p| p.key && (quiet || s.audio_at(p.time) <= ready)).map(|p| p.time)
            });
            let upto = upto.unwrap_or(from).max(from);
            next.get_or_insert(from);
            let video: Vec<Packet> = st.video.iter().filter(|p| p.time >= from && p.time < upto).cloned().collect();
            let mut audio = sound_of(s, st.audio.iter().cloned(), from, upto);
            audio.retain(|p| p.time > heard);
            (video, audio, upto)
        };
        if !video.is_empty() {
            let (mut v, mut a) = (vec![], vec![]);
            video.iter().try_for_each(|p| reader.read(p, &mut v))?;
            audio.iter().try_for_each(|p| reader.read(p, &mut a))?;
            let aus: Vec<Sample> = audio.iter().map(|p| Sample { size: p.size, dur: mp4::AAC_FRAME, key: true }).collect();
            out.push(&samples(s, &video, upto), &v, &aus, &a)?;
            heard = audio.last().map_or(heard, |p| p.time);
            next = Some(upto);
        }
        if last.is_some() {
            let secs = out.seconds();
            out.finish()?;
            return Ok(secs);
        }
        for _ in 0..10 {
            if end.load(SeqCst) != i64::MAX {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_keep_the_shape_of_the_screen() {
        assert_eq!(video_size(3440, 1440, Some(1080)), (2580, 1080));
        assert_eq!(video_size(3440, 1440, Some(1440)), (3440, 1440));
        assert_eq!(video_size(1920, 1080, Some(1440)), (1920, 1080));
        assert_eq!(video_size(1920, 1080, None), (1920, 1080));
        assert_eq!(video_size(5120, 1440, None), (4096, 1152));
        assert_eq!(video_size(1366, 768, Some(720)), (1280, 720));
    }
}
