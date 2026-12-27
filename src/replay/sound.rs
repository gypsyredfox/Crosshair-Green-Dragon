//! What the PC plays, plus the microphone, as one AAC track. Each block of sound carries the moment it was captured and
//! goes to its place on the same clock the pictures use, so sound and image cannot drift apart. The AAC encoder is the
//! one that comes with Windows.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{Result, GUID};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

const RATE: i64 = super::mp4::AUDIO_RATE as i64;
const FRAME: usize = super::mp4::AAC_FRAME as usize;
/// Sound this recent may still be on its way from the device.
const LATE: i64 = RATE * 200 / 1000;
/// What the PC plays is copied one period of the Windows sound engine before it is heard (measured: 10 ms, constant;
/// see `bursts_land_on_the_clock`).
const AHEAD: i64 = RATE / 100;
const NEVER: i64 = i64::MIN;

/// A stretch of the sound to come, both sources added up. Position 0 is the moment `zero` of the clock.
struct Mix {
    base: i64,
    data: std::collections::VecDeque<[f32; 2]>,
}

impl Mix {
    fn add(&mut self, at: i64, s: &[[f32; 2]]) {
        for (i, v) in s.iter().enumerate() {
            let k = at + i as i64 - self.base;
            if k < 0 {
                continue;
            }
            let k = k as usize;
            if k >= self.data.len() {
                self.data.resize(k + 1, [0.0; 2]);
            }
            self.data[k][0] += v[0];
            self.data[k][1] += v[1];
        }
    }
    fn take(&mut self, n: usize) -> Vec<[f32; 2]> {
        let have = self.data.len().min(n);
        let mut v: Vec<_> = self.data.drain(..have).collect();
        v.resize(n, [0.0; 2]);
        self.base += n as i64;
        v
    }
}

/// Where the next block goes: right after the previous one, nudged a sample at a time when the device's clock and the
/// PC's drift apart, and moved outright after a real gap.
fn place(next: &mut i64, target: i64, n: i64) -> (i64, i64) {
    let off = if *next == NEVER { NEVER } else { target - *next };
    if off == NEVER || off.abs() > RATE * 40 / 1000 {
        *next = target + n;
        return (target, 0);
    }
    let nudge = if off > RATE * 3 / 1000 { 1 } else if off < -RATE * 3 / 1000 { -1 } else { 0 };
    let at = *next;
    *next += n + nudge;
    (at, nudge)
}

pub struct Sound {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Sound {
    /// `each` receives every AAC block with the position (in samples) of its first sample.
    pub fn start(zero: i64, desktop: bool, mic: String, each: impl FnMut(i64, &[u8]) + Send + 'static) -> Option<Sound> {
        if !desktop && mic.is_empty() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mix = Arc::new(Mutex::new(Mix { base: 0, data: Default::default() }));
        let mut threads = vec![];
        let sources = [desktop.then(String::new), (!mic.is_empty()).then_some(mic)];
        for (loopback, name) in [true, false].into_iter().zip(sources).filter_map(|(l, n)| n.map(|n| (l, n))) {
            let (stop, mix) = (stop.clone(), mix.clone());
            threads.push(std::thread::spawn(move || {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                // A device that went away, or another one chosen in Windows: open again, the rest goes on.
                while !stop.load(Ordering::Relaxed) {
                    let _ = listen(loopback, &name, zero, &mix, &stop);
                    (0..10).take_while(|_| !stop.load(Ordering::Relaxed)).for_each(|_| std::thread::sleep(Duration::from_millis(50)));
                }
            }));
        }
        let end = stop.clone();
        threads.push(std::thread::spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if let Err(e) = pack(zero, &mix, &end, each) {
                super::note(&format!("som sem codificador: {e}"));
            }
        }));
        Some(Sound { stop, threads })
    }
}
impl Drop for Sound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.threads.drain(..).for_each(|t| {
            let _ = t.join();
        });
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn friendly(d: &IMMDevice) -> Option<String> {
    unsafe { Some(d.OpenPropertyStore(STGM_READ).ok()?.GetValue(&PKEY_Device_FriendlyName).ok()?.to_string()) }
}

/// Names of the microphones that are plugged in.
pub fn microphones() -> Vec<String> {
    let run = || -> Result<Vec<String>> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let all = enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            Ok((0..all.GetCount()?).filter_map(|i| friendly(&all.Item(i).ok()?)).collect())
        }
    };
    run().unwrap_or_default()
}

fn device(en: &IMMDeviceEnumerator, loopback: bool, name: &str) -> Result<IMMDevice> {
    unsafe {
        if loopback {
            return en.GetDefaultAudioEndpoint(eRender, eConsole);
        }
        let all = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        (0..all.GetCount()?).filter_map(|i| all.Item(i).ok()).find(|d| friendly(d).as_deref() == Some(name)).ok_or_else(|| E_FAIL.into())
    }
}

fn id(d: &IMMDevice) -> Option<String> {
    unsafe {
        let p = d.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// Records one device until it goes away, stops being the one in use, or the recording ends.
fn listen(loopback: bool, name: &str, zero: i64, mix: &Mutex<Mix>, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let en = enumerator()?;
        let dev = device(&en, loopback, name)?;
        let mine = id(&dev);
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        // Always the same format: Windows itself converts from whatever the device uses (7.1, 96 kHz...).
        let f = WAVEFORMATEX { wFormatTag: 3, nChannels: 2, nSamplesPerSec: RATE as u32, nAvgBytesPerSec: RATE as u32 * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY | if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
        // Emptied 25 times a second, with room for 12 times that: few wake-ups, and a busy PC loses nothing.
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 5_000_000, 0, &f, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let (mut next, mut checked) = (NEVER, std::time::Instant::now());
        let result = loop {
            if stop.load(Ordering::Relaxed) {
                break Ok(());
            }
            std::thread::sleep(Duration::from_millis(40));
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut n, mut fl, mut qpc) = (std::ptr::null_mut(), 0, 0, 0u64);
                capture.GetBuffer(&mut data, &mut n, &mut fl, None, Some(&mut qpc))?;
                if n > 0 {
                    let target = ((qpc as i64 - zero) as i128 * RATE as i128 / 10_000_000) as i64 + if loopback { AHEAD } else { 0 };
                    let (at, nudge) = place(&mut next, target, n as i64);
                    if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                        let mut s = std::slice::from_raw_parts(data as *const [f32; 2], n as usize).to_vec();
                        match nudge {
                            1 => s.push(s[s.len() - 1]),
                            -1 => drop(s.pop()),
                            _ => {}
                        }
                        if let Ok(mut m) = mix.lock() {
                            m.add(at, &s);
                        }
                    }
                }
                capture.ReleaseBuffer(n)?;
            }
            if checked.elapsed() > Duration::from_secs(3) {
                checked = std::time::Instant::now();
                if loopback && en.GetDefaultAudioEndpoint(eRender, eConsole).ok().and_then(|d| id(&d)) != mine {
                    break Ok(());
                }
            }
        };
        let _ = client.Stop();
        result
    }
}

/// AudioSpecificConfig of what `Aac` makes: AAC-LC, 48 kHz, stereo.
pub const CONFIG: [u8; 2] = [0x11, 0x90];

struct Aac(IMFTransform);

impl Aac {
    fn new() -> Result<Aac> {
        const MICROSOFT_AAC: GUID = GUID::from_u128(0x93AF0C51_2275_45D2_A35B_F2BA21CAED00);
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let t: IMFTransform = CoCreateInstance(&MICROSOFT_AAC, None, CLSCTX_INPROC_SERVER)?;
            let kind = |sub: &GUID| -> Result<IMFMediaType> {
                let m = MFCreateMediaType()?;
                m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                m.SetGUID(&MF_MT_SUBTYPE, sub)?;
                m.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                m.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
                m.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                Ok(m)
            };
            let out = kind(&MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
            let inp = kind(&MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * 4)?;
            t.SetInputType(0, &inp, 0)?;
            t.SetOutputType(0, &out, 0)?;
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            Ok(Aac(t))
        }
    }

    /// Takes one block of sound and gives back the AAC blocks that are ready.
    fn push(&mut self, s: &[[f32; 2]], mut each: impl FnMut(&[u8])) -> Result<()> {
        unsafe {
            let n = s.len() as u32 * 4;
            let b = MFCreateMemoryBuffer(n)?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None)?;
            let to = std::slice::from_raw_parts_mut(p as *mut [i16; 2], s.len());
            for (t, v) in to.iter_mut().zip(s) {
                *t = [soft(v[0]), soft(v[1])];
            }
            b.Unlock()?;
            b.SetCurrentLength(n)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&b)?;
            sample.SetSampleTime(0)?;
            self.0.ProcessInput(0, &sample, 0)?;
            loop {
                let out = MFCreateSample()?;
                let room = MFCreateMemoryBuffer(8192)?;
                out.AddBuffer(&room)?;
                let mut o = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(out)), ..Default::default() }];
                let mut st = 0;
                let r = self.0.ProcessOutput(0, &mut o, &mut st);
                drop(ManuallyDrop::take(&mut o[0].pSample));
                drop(ManuallyDrop::take(&mut o[0].pEvents));
                match r {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    r => r?,
                }
                let (mut p, mut len) = (std::ptr::null_mut(), 0);
                room.Lock(&mut p, None, Some(&mut len))?;
                if len > 0 {
                    each(std::slice::from_raw_parts(p, len as usize));
                }
                room.Unlock()?;
            }
        }
    }
}

/// Two loud sources added up are rounded off near the limit instead of crackling.
fn soft(v: f32) -> i16 {
    const K: f32 = 0.85;
    let a = v.abs();
    let a = if a > K { K + (1.0 - K) * ((a - K) / (1.0 - K)).tanh() } else { a };
    (a.copysign(v) * 32767.0) as i16
}

fn pack(zero: i64, mix: &Mutex<Mix>, stop: &AtomicBool, mut each: impl FnMut(i64, &[u8])) -> Result<()> {
    let mut aac = Aac::new()?;
    let mut n = 0i64;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        let until = ((super::now() - zero) as i128 * RATE as i128 / 10_000_000) as i64 - LATE;
        loop {
            let Ok(mut m) = mix.lock() else { return Ok(()) };
            if m.base + FRAME as i64 > until {
                break;
            }
            let s = m.take(FRAME);
            drop(m);
            aac.push(&s, |b| {
                // Block n decodes to exactly the samples of block n (measured, see `clicks_land_in_place`).
                each(n * FRAME as i64, b);
                n += 1;
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_follow_the_clock() {
        let mut next = NEVER;
        assert_eq!(place(&mut next, 1000, 480), (1000, 0));
        assert_eq!(place(&mut next, 1482, 480), (1480, 0)); // jitter: glued to the previous one
        assert_eq!(place(&mut next, 1960 + 200, 480), (1960, 1)); // 4 ms behind: one extra sample
        assert_eq!(next, 2441);
        assert_eq!(place(&mut next, 60_000, 480), (60_000, 0)); // silence in between
    }

    fn adts(out: &mut Vec<u8>, b: &[u8]) {
        let n = b.len() as u32 + 7;
        out.extend([0xFF, 0xF1, 0x4C, 0x80 | (n >> 11) as u8, (n >> 3) as u8, ((n & 7) << 5) as u8 | 0x1F, 0xFC]);
        out.extend_from_slice(b);
    }

    /// Plays short, faint 16 kHz bursts and prints where the device's clock says they came out; `testes/pulsos.py` finds
    /// them in the track. `CGD_ADTS=file cargo test bursts -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bursts_land_on_the_clock() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let zero = super::super::now();
            let got = Arc::new(Mutex::new((None, vec![])));
            let g = got.clone();
            let sound = Sound::start(zero, true, String::new(), move |at, b| {
                let mut g = g.lock().unwrap();
                g.0.get_or_insert(at);
                adts(&mut g.1, b);
            });
            let c: IAudioClient = enumerator().unwrap().GetDefaultAudioEndpoint(eRender, eConsole).unwrap().Activate(CLSCTX_ALL, None).unwrap();
            let f = WAVEFORMATEX { wFormatTag: 3, nChannels: 2, nSamplesPerSec: RATE as u32, nAvgBytesPerSec: RATE as u32 * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
            c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 2_000_000, 0, &f, None).unwrap();
            let r: IAudioRenderClient = c.GetService().unwrap();
            let clock: IAudioClock = c.GetService().unwrap();
            let hz = clock.GetFrequency().unwrap() as f64;
            let size = c.GetBufferSize().unwrap();
            let mut n = 0u64;
            let mut fill = || {
                let k = size - c.GetCurrentPadding().unwrap();
                if k > 0 {
                    let p = r.GetBuffer(k).unwrap() as *mut [f32; 2];
                    for i in 0..k as usize {
                        let at = n % 48_000;
                        let v = if (24_000..24_480).contains(&at) { 0.02 * (at as f32 * std::f32::consts::TAU / 3.0).sin() } else { 0.0 };
                        *p.add(i) = [v; 2];
                        n += 1;
                    }
                    r.ReleaseBuffer(k, 0).unwrap();
                }
            };
            fill();
            c.Start().unwrap();
            let mut times = vec![];
            for _ in 0..80 {
                std::thread::sleep(Duration::from_millis(100));
                fill();
                let (mut pos, mut qpc) = (0, 0);
                clock.GetPosition(&mut pos, Some(&mut qpc)).unwrap();
                times.push(((qpc as i64 - zero) as f64 / 1e7 * RATE as f64) - pos as f64 / hz * RATE as f64);
            }
            drop(sound);
            times.sort_by(f64::total_cmp);
            let g = got.lock().unwrap();
            println!("INICIO {} PULSO {}", g.0.unwrap(), times[times.len() / 2] + 24_000.0);
            std::fs::write(std::env::var("CGD_ADTS").unwrap(), &g.1).unwrap();
        }
    }

    /// Clicks at known places, for `testes/cliques.py` to find where they come out: `CGD_ADTS=file cargo test clicks -- --ignored`.
    #[test]
    #[ignore]
    fn clicks_land_in_place() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let mut aac = Aac::new().unwrap();
        let mut out = vec![];
        for f in 0..200usize {
            let block: Vec<[f32; 2]> = (0..FRAME).map(|i| if (f * FRAME + i) % 24_000 == 12_345 { [0.8; 2] } else { [0.0; 2] }).collect();
            aac.push(&block, |b| {
                adts(&mut out, b);
            })
            .unwrap();
        }
        std::fs::write(std::env::var("CGD_ADTS").unwrap(), out).unwrap();
    }

    #[test]
    fn sources_add_up_in_place() {
        let mut m = Mix { base: 0, data: Default::default() };
        m.add(2, &[[0.5, 0.0], [0.5, 0.0]]);
        m.add(-1, &[[1.0, 1.0], [0.25, 0.25]]);
        assert_eq!(m.take(3), vec![[0.25, 0.25], [0.0, 0.0], [0.5, 0.0]]);
        m.add(3, &[[0.0, 0.5]]);
        assert_eq!(m.take(2), vec![[0.5, 0.5], [0.0, 0.0]]);
        assert!(soft(3.0) == 32767 || soft(3.0) > 32000);
        assert_eq!(soft(-0.5), -16383);
    }
}
