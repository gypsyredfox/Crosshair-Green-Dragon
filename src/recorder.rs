//! The recorder for NVIDIA cards: this same EXE started with "--record", as a process of its own.
//! It does what ShadowPlay does with what Windows gives to every program: the picture never leaves the card, one light
//! copy per image, the card's own video encoder fed directly, and several images on their way at once, so a game holding
//! the card at 100% makes the recording late by a few hundredths of a second instead of making it lose images.
//!
//! FFmpeg's own capture could not do that: it keeps two images in the queue, redraws each one through a shader at normal
//! priority, and waits for one before asking for the next.
//!
//! Output: H.264 in IVF (each image with its time) on standard output. Once a second, "s <slots> <new images> <class>" on
//! standard error. FFmpeg only joins it with the sound and cuts the pieces, without touching the card.
use crate::nvenc::api::*;
use std::collections::VecDeque;
use std::io::Write;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::os::windows::io::FromRawHandle;
use std::time::{Duration, Instant};
use windows::core::{w, Interface, Result as WinResult};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Images on their way to the encoder. With the capture's own four, this is less video memory than FFmpeg took.
const RING: usize = 6;
const CAPTURE_BUFFERS: i32 = 4;
const NVIDIA: u32 = 0x10DE;

/// GPU classes as Windows numbers them.
const HIGH: i32 = 4;
const REALTIME: i32 = 5;

pub struct Job {
    pub monitor: isize,
    pub fps: u32,
    pub w: u32,
    pub h: u32,
    /// Bits per second.
    pub bitrate: u32,
    /// Time zero, in the performance counter's 100 ns units (the sound uses the same).
    pub zero: u64,
    /// "Qualidade máxima": may take the realtime class. "Equilibrado" stops at high.
    pub may_realtime: bool,
}

impl Job {
    pub fn args(&self) -> Vec<String> {
        vec!["--record".into(), self.monitor.to_string(), self.fps.to_string(), self.w.to_string(), self.h.to_string(), self.bitrate.to_string(), self.zero.to_string(), (self.may_realtime as u8).to_string()]
    }
    fn read(a: &[String]) -> Option<Job> {
        let n = |i: usize| a.get(i).and_then(|v| v.parse::<i64>().ok());
        Some(Job { monitor: n(0)? as isize, fps: (n(1)? as u32).clamp(1, 240), w: n(2)? as u32, h: n(3)? as u32, bitrate: n(4)? as u32, zero: n(5)? as u64, may_realtime: n(6)? == 1 })
    }
}

/// Entry of the "--record" process. The exit code only says that it ended: the reason goes to standard error.
pub fn host_main(args: &[String]) -> i32 {
    if let [what, monitor] = args {
        return if what == "probe" && monitor.parse().is_ok_and(|m| unsafe { probe(m) }.is_ok()) { 0 } else { 1 };
    }
    let Some(job) = Job::read(args) else { return 2 };
    match unsafe { record(&job) } {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// This process's turn on the card. Returns the class Windows reports afterwards.
unsafe fn set_class(class: i32) -> i32 {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let Ok(gdi) = LoadLibraryW(w!("gdi32.dll")) else { return 0 };
    let (Some(set), Some(get)) = (
        GetProcAddress(gdi, windows::core::s!("D3DKMTSetProcessSchedulingPriorityClass")),
        GetProcAddress(gdi, windows::core::s!("D3DKMTGetProcessSchedulingPriorityClass")),
    ) else {
        return 0;
    };
    let set: unsafe extern "system" fn(HANDLE, i32) -> i32 = std::mem::transmute(set);
    let get: unsafe extern "system" fn(HANDLE, *mut i32) -> i32 = std::mem::transmute(get);
    let mut now = 0;
    // Asked first: setting it again, even to the same class, makes the card reorganize its queues under the game.
    if get(GetCurrentProcess(), &mut now) == 0 && now == class {
        return now;
    }
    let _ = set(GetCurrentProcess(), class);
    if get(GetCurrentProcess(), &mut now) == 0 {
        now
    } else {
        0
    }
}

/// The class asked for, or high when Windows refuses it.
unsafe fn take_class(want: i32) -> i32 {
    let got = set_class(want);
    if got == want || want == HIGH { got } else { set_class(HIGH) }
}

/// The NVIDIA card that drives this monitor.
unsafe fn adapter_of(monitor: HMONITOR) -> Result<IDXGIAdapter1, String> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| format!("dxgi {e}"))?;
    let mut i = 0;
    while let Ok(a) = factory.EnumAdapters1(i) {
        i += 1;
        let mut j = 0;
        while let Ok(o) = a.EnumOutputs(j) {
            j += 1;
            if o.GetDesc().is_ok_and(|d| d.Monitor == monitor) {
                return if a.GetDesc1().is_ok_and(|d| d.VendorId == NVIDIA) { Ok(a) } else { Err("monitor em outra placa".into()) };
            }
        }
    }
    Err("monitor sem placa".into())
}

/// Whether this card encodes for us. Draws nothing, so the answer comes at once even with a game holding the card.
unsafe fn probe(monitor: isize) -> Result<(), String> {
    let mut dev = None;
    D3D11CreateDevice(&adapter_of(HMONITOR(monitor as *mut _))?, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).map_err(|e| e.to_string())?;
    let job = Job { monitor, fps: 60, w: 1280, h: 720, bitrate: 8_000_000, zero: 0, may_realtime: false };
    Encoder::new(&dev.ok_or("placa")?, &job, &[]).map(|_| ())
}

unsafe fn texture(dev: &ID3D11Device, w: u32, h: u32) -> WinResult<ID3D11Texture2D> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut t = None;
    dev.CreateTexture2D(&d, None, Some(&mut t))?;
    let t = t.ok_or_else(windows::core::Error::empty)?;
    // With the video memory full, Windows moves out what matters least: not these.
    t.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0);
    Ok(t)
}

/// Reduces the picture on the card, for a clip smaller than the screen.
struct Scaler {
    dev: ID3D11VideoDevice,
    ctx: ID3D11VideoContext,
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
}

impl Scaler {
    unsafe fn new(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, from: (u32, u32), to: (u32, u32), fps: u32) -> WinResult<Scaler> {
        let dev: ID3D11VideoDevice = dev.cast()?;
        let ctx: ID3D11VideoContext = ctx.cast()?;
        let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
        let d = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let en = dev.CreateVideoProcessorEnumerator(&d)?;
        let vp = dev.CreateVideoProcessor(&en, 0)?;
        ctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
        // The driver's "improvements" would change the game's colours.
        ctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
        let all = RECT { left: 0, top: 0, right: from.0 as i32, bottom: from.1 as i32 };
        ctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&all));
        Ok(Scaler { dev, ctx, en, vp })
    }
    unsafe fn draw(&self, from: &ID3D11Texture2D, to: &ID3D11Texture2D) -> WinResult<()> {
        let di = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
        let out = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
        let (mut iv, mut ov) = (None, None);
        self.dev.CreateVideoProcessorInputView(from, &self.en, &di, Some(&mut iv))?;
        self.dev.CreateVideoProcessorOutputView(to, &self.en, &out, Some(&mut ov))?;
        let mut s = [D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(iv), ..Default::default() }];
        let r = self.ctx.VideoProcessorBlt(&self.vp, ov.as_ref(), 0, &s);
        ManuallyDrop::drop(&mut s[0].pInputSurface);
        r
    }
}

/// A zeroed NVIDIA structure. Some of its enumerations have no zero value, so the fields that matter are set right after.
unsafe fn blank<T>() -> T {
    MaybeUninit::<T>::zeroed().assume_init()
}

struct Encoder {
    f: Box<NV_ENCODE_API_FUNCTION_LIST>,
    h: *mut std::ffi::c_void,
    /// Per ring place: the texture as the encoder knows it, the buffer its video comes out of, and the event that says it is ready.
    places: Vec<(*mut std::ffi::c_void, *mut std::ffi::c_void, HANDLE)>,
    /// Sent and not collected yet, oldest first: ring place, mapped input, and whether it stands on its own.
    busy: VecDeque<(usize, *mut std::ffi::c_void, bool)>,
    lost_in_a_row: u32,
    /// After a loss, the next image must stand on its own.
    need_key: bool,
    /// Images that lean on a lost one would come out broken: dropped until the next that stands on its own.
    skip_to_key: bool,
}

/// Calls one of the driver's functions; Err says which and why.
macro_rules! nv {
    ($e:expr, $f:ident, $($a:expr),*) => {{
        let r = ($e.f.$f.ok_or(concat!("nvenc sem ", stringify!($f)))?)($e.h, $($a),*);
        if r != NVENCSTATUS::NV_ENC_SUCCESS { return Err(format!("{} {:?}", stringify!($f), r)); }
    }};
}

impl Encoder {
    unsafe fn new(dev: &ID3D11Device, job: &Job, ring: &[ID3D11Texture2D]) -> Result<Encoder, String> {
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
        let dll = LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|e| format!("nvenc {e}"))?;
        let create = GetProcAddress(dll, windows::core::s!("NvEncodeAPICreateInstance")).ok_or("nvenc sem entrada")?;
        let create: unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS = std::mem::transmute(create);
        let mut f: Box<NV_ENCODE_API_FUNCTION_LIST> = Box::new(blank());
        f.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        let r = create(&mut *f);
        if r != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("nvenc {r:?}"));
        }

        let mut open: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = blank();
        open.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        open.deviceType = NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
        open.device = dev.as_raw();
        open.apiVersion = NVENCAPI_VERSION;
        let mut h = std::ptr::null_mut();
        let r = (f.nvEncOpenEncodeSessionEx.ok_or("nvenc sem sessão")?)(&mut open, &mut h);
        if r != NVENCSTATUS::NV_ENC_SUCCESS {
            return Err(format!("sessão {r:?}"));
        }
        let mut e = Encoder { f, h, places: vec![], busy: VecDeque::new(), lost_in_a_row: 0, need_key: false, skip_to_key: true };

        // Same preset, bitrate and options the FFmpeg recorder was tuned with, so clips look and weigh the same.
        let tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_HIGH_QUALITY;
        let mut preset: Box<NV_ENC_PRESET_CONFIG> = Box::new(blank());
        preset.version = NV_ENC_PRESET_CONFIG_VER;
        preset.presetCfg.version = NV_ENC_CONFIG_VER;
        nv!(e, nvEncGetEncodePresetConfigEx, NV_ENC_CODEC_H264_GUID, NV_ENC_PRESET_P4_GUID, tuning, &mut *preset);
        let cfg = &mut preset.presetCfg;
        cfg.version = NV_ENC_CONFIG_VER;
        cfg.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
        // Key images are asked for by time (every 2 s), not by count.
        cfg.gopLength = u32::MAX;
        cfg.frameIntervalP = 1;
        let rc = &mut cfg.rcParams;
        rc.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
        rc.averageBitRate = job.bitrate;
        rc.maxBitRate = job.bitrate;
        rc.vbvBufferSize = job.bitrate;
        // These would use the same part of the card the game draws with.
        rc.multiPass = NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
        rc.set_enableLookahead(0);
        rc.lookaheadDepth = 0;
        rc.set_enableAQ(0);
        rc.set_enableTemporalAQ(0);
        let x = &mut cfg.encodeCodecConfig.h264Config;
        x.idrPeriod = u32::MAX;
        x.set_repeatSPSPPS(1);
        x.set_outputAUD(1);
        // What the encoder makes out of the screen's RGB: BT.601 matrix, limited range (without this, players guess wrong).
        let v = &mut x.h264VUIParameters;
        v.videoSignalTypePresentFlag = 1;
        v.videoFormat = NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
        v.videoFullRangeFlag = 0;
        v.colourDescriptionPresentFlag = 1;
        v.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
        v.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_SRGB;
        v.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT470BG;
        // Says no image is shown out of order, so nobody holds images back waiting for one.
        v.bitstreamRestrictionFlag = 1;

        let mut init: Box<NV_ENC_INITIALIZE_PARAMS> = Box::new(blank());
        init.version = NV_ENC_INITIALIZE_PARAMS_VER;
        init.encodeGUID = NV_ENC_CODEC_H264_GUID;
        init.presetGUID = NV_ENC_PRESET_P4_GUID;
        init.encodeWidth = job.w;
        init.encodeHeight = job.h;
        init.darWidth = job.w;
        init.darHeight = job.h;
        init.maxEncodeWidth = job.w;
        init.maxEncodeHeight = job.h;
        init.frameRateNum = job.fps;
        init.frameRateDen = 1;
        init.enablePTD = 1;
        // The driver signals each finished image. Asking it instead ("do not wait") ended in false "out of memory" errors.
        init.enableEncodeAsync = 1;
        init.tuningInfo = tuning;
        init.encodeConfig = cfg;
        nv!(e, nvEncInitializeEncoder, &mut *init);

        for t in ring {
            let mut r: NV_ENC_REGISTER_RESOURCE = blank();
            r.version = NV_ENC_REGISTER_RESOURCE_VER;
            r.resourceType = NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
            r.width = job.w;
            r.height = job.h;
            r.resourceToRegister = t.as_raw();
            r.bufferFormat = NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_ARGB;
            r.bufferUsage = NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE;
            nv!(e, nvEncRegisterResource, &mut r);
            let mut b: NV_ENC_CREATE_BITSTREAM_BUFFER = blank();
            b.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            nv!(e, nvEncCreateBitstreamBuffer, &mut b);
            let ready = windows::Win32::System::Threading::CreateEventW(None, false, false, None).map_err(|x| format!("evento {x}"))?;
            let mut v: NV_ENC_EVENT_PARAMS = blank();
            v.version = NV_ENC_EVENT_PARAMS_VER;
            v.completionEvent = ready.0;
            nv!(e, nvEncRegisterAsyncEvent, &mut v);
            e.places.push((r.registeredResource, b.bitstreamBuffer, ready));
        }
        Ok(e)
    }

    unsafe fn send(&mut self, place: usize, job: &Job, time: i64, key: bool) -> Result<(), String> {
        let (texture, out, ready) = self.places[place];
        let mut m: NV_ENC_MAP_INPUT_RESOURCE = blank();
        m.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        m.registeredResource = texture;
        nv!(self, nvEncMapInputResource, &mut m);
        let mut p: Box<NV_ENC_PIC_PARAMS> = Box::new(blank());
        p.version = NV_ENC_PIC_PARAMS_VER;
        p.inputWidth = job.w;
        p.inputHeight = job.h;
        p.inputPitch = job.w;
        p.inputBuffer = m.mappedResource;
        p.bufferFmt = m.mappedBufferFmt;
        p.outputBitstream = out;
        p.completionEvent = ready.0;
        p.pictureStruct = NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
        p.inputTimeStamp = time as u64;
        p.inputDuration = 1;
        if key {
            p.encodePicFlags = NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32 | NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32;
        }
        let r = (self.f.nvEncEncodePicture.ok_or("nvenc sem envio")?)(self.h, &mut *p);
        if r != NVENCSTATUS::NV_ENC_SUCCESS {
            let _ = (self.f.nvEncUnmapInputResource.ok_or("nvenc")?)(self.h, m.mappedResource);
            return Err(format!("nvEncEncodePicture {r:?}"));
        }
        self.busy.push_back((place, m.mappedResource, key));
        Ok(())
    }

    /// The oldest image, if its video is ready (or once it is, with `wait`): freed ring place, and its time and video.
    /// The video is None when the card could not make it (video memory full for an instant): that image alone is lost.
    unsafe fn collect(&mut self, wait: bool) -> Result<Option<(usize, Option<(i64, Vec<u8>)>)>, String> {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        let Some(&(place, mapped, key)) = self.busy.front() else { return Ok(None) };
        let (_, buffer, ready) = self.places[place];
        if WaitForSingleObject(ready, if wait { 5000 } else { 0 }) != WAIT_OBJECT_0 {
            return if wait { Err("o codificador parou de responder".into()) } else { Ok(None) };
        }
        self.busy.pop_front();
        let mut l: Box<NV_ENC_LOCK_BITSTREAM> = Box::new(blank());
        l.version = NV_ENC_LOCK_BITSTREAM_VER;
        l.outputBitstream = buffer;
        let r = (self.f.nvEncLockBitstream.ok_or("nvenc sem leitura")?)(self.h, &mut *l);
        self.skip_to_key &= !key;
        let made = if r == NVENCSTATUS::NV_ENC_SUCCESS {
            let video = std::slice::from_raw_parts(l.bitstreamBufferPtr as *const u8, l.bitstreamSizeInBytes as usize).to_vec();
            let time = l.outputTimeStamp as i64;
            nv!(self, nvEncUnlockBitstream, buffer);
            self.lost_in_a_row = 0;
            (!self.skip_to_key).then_some((time, video))
        } else {
            self.lost(format!("nvEncLockBitstream {r:?}"))?;
            None
        };
        nv!(self, nvEncUnmapInputResource, mapped);
        Ok(Some((place, made)))
    }

    /// One image less is nothing; many in a row mean the encoder is gone.
    fn lost(&mut self, why: String) -> Result<(), String> {
        self.lost_in_a_row += 1;
        self.need_key = true;
        self.skip_to_key = true;
        if self.lost_in_a_row == 1 {
            eprintln!("n imagem perdida: {why}");
        }
        if self.lost_in_a_row > 30 { Err(why) } else { Ok(()) }
    }
}

/// Waits on a precise timer: the usual sleep is off by up to a whole image.
struct Clock {
    timer: HANDLE,
}

impl Clock {
    unsafe fn new() -> Clock {
        use windows::Win32::System::Threading::{CreateWaitableTimerExW, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS};
        Clock { timer: CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).unwrap_or_default() }
    }
    unsafe fn until(&self, when: u64) {
        use windows::Win32::System::Threading::{SetWaitableTimer, WaitForSingleObject};
        let left = when as i64 - crate::clips::qpc_now() as i64;
        if left <= 0 {
            return;
        }
        if self.timer.is_invalid() || SetWaitableTimer(self.timer, &-left, 0, None, None, false).is_err() {
            std::thread::sleep(Duration::from_micros(left as u64 / 10));
            return;
        }
        WaitForSingleObject(self.timer, 200);
    }
}

/// `now` goes in the clip at this instant, `held` waits for the next; each with the time it was shown (100 ns). Returns
/// the one left over: the oldest, unless the two newest are much closer together. Then it is the middle one, because
/// something else moved on the screen (the pointer) right after the game's image, and the older one is still unseen.
fn next_pair<T>(now: &mut Option<(i64, T)>, held: &mut Option<(i64, T)>, new: (i64, T)) -> Option<(i64, T)> {
    let Some(first) = now.as_ref().map(|n| n.0) else {
        *now = Some(new);
        return None;
    };
    let last = new.0;
    let middle = held.replace(new)?;
    if last - middle.0 + 20_000 < middle.0 - first {
        return Some(middle);
    }
    now.replace(middle)
}

unsafe fn record(job: &Job) -> Result<(), String> {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    use windows::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE};
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
    let e = |what: &'static str| move |x: windows::core::Error| format!("{what}: {x}");
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);

    // The class has to be there before the card is opened.
    // Measured with a game holding the card at 99% (2026-12-26): high got 0 to 4 new images a second, realtime 60. So
    // realtime from the first image, and never given up because of few new images: a still screen gives few as well.
    let class_wanted = if job.may_realtime { REALTIME } else { HIGH };
    let mut class = take_class(class_wanted);

    let monitor = HMONITOR(job.monitor as *mut _);
    let adapter = adapter_of(monitor)?;
    let (mut dev, mut ctx) = (None, None);
    D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)).map_err(e("placa"))?;
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev.ok_or("placa")?, ctx.ok_or("placa")?);
    if let Ok(m) = dev.cast::<ID3D11Multithread>() {
        let _ = m.SetMultithreadProtected(true);
    }
    let dxgi: IDXGIDevice = dev.cast().map_err(e("dxgi"))?;
    // Realtime is already ahead of the game. The highest place inside it would also be ahead of Windows' own drawing of the
    // screen, and the game would seem to stutter.
    let _ = dxgi.SetGPUThreadPriority(if class == REALTIME { 0 } else { 7 });
    // Some drivers only take it once the card is open.
    if class != class_wanted {
        class = take_class(class_wanted);
    }

    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(e("captura"))?;
    let item: GraphicsCaptureItem = interop.CreateForMonitor(monitor).map_err(e("monitor"))?;
    let size = item.Size().map_err(e("tamanho"))?;
    let from = (size.Width as u32, size.Height as u32);

    let ring = (0..RING).map(|_| texture(&dev, job.w, job.h)).collect::<WinResult<Vec<_>>>().map_err(e("memória de vídeo"))?;
    // One column or row less, on screens with an odd size, is a crop; anything else is a reduction.
    let scaler = if from.0 - job.w.min(from.0) <= 1 && from.1 - job.h.min(from.1) <= 1 { None } else { Some(Scaler::new(&dev, &ctx, from, (job.w, job.h), job.fps).map_err(e("redução"))?) };
    let mut enc = Encoder::new(&dev, job, &ring)?;

    let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).and_then(|d| d.cast()).map_err(e("captura"))?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, CAPTURE_BUFFERS, size).map_err(e("captura"))?;
    let session: GraphicsCaptureSession = pool.CreateCaptureSession(&item).map_err(e("captura"))?;
    let _ = session.SetIsBorderRequired(false);
    // Twice as many images as the clip takes. Each one costs the card a copy of the whole screen, so not all 165 of the
    // monitor: `held` evens out the ones that arrive in pairs.
    let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: (10_000_000 / (job.fps as i64 * 2)).max(10_000) });
    session.StartCapture().map_err(e("captura"))?;

    // Writing has a thread of its own: a slow disk does not hold the capture. 20 s behind means nobody is reading.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(job.fps as usize * 20);
    let out = GetStdHandle(STD_OUTPUT_HANDLE).map_err(e("saída"))?;
    let mut out = std::fs::File::from_raw_handle(out.0);
    std::thread::spawn(move || {
        while let Ok(b) = rx.recv() {
            if out.write_all(&b).is_err() {
                std::process::exit(0);
            }
        }
    });
    // The first image delivered also stands for the instants before it, so picture and sound begin together.
    let begun = std::cell::Cell::new(false);
    let send = |time: i64, video: &[u8]| tx.try_send(ivf_frame(if begun.replace(true) { time } else { 0 }, video)).map_err(|_| "ninguém lendo".to_string());
    tx.send(ivf_header(job.w, job.h, job.fps)).map_err(|_| "saída")?;

    let clock = Clock::new();
    // An image reaches this point some 20 ms after it was shown (measured against the sound): each instant is looked at
    // that much later, and keeps its own time.
    let zero = job.zero + 200_000;
    let at = |slot: i64| zero + (slot as u64 * 10_000_000) / job.fps as u64;
    let slot_now = || (crate::clips::qpc_now().saturating_sub(zero) as i128 * job.fps as i128 / 10_000_000) as i64;
    let mut free: Vec<usize> = (0..RING).collect();
    let mut last: Option<usize> = None;
    let mut held: Option<(i64, Direct3D11CaptureFrame)> = None;
    let mut slot = slot_now() + 1;
    let mut key_at = 0i64;
    let (mut sent_at, mut new_at) = (0i64, 0i64);
    let (mut slots, mut fresh, mut second) = (0u32, 0u32, Instant::now());
    let began = Instant::now();
    // NVIDIA's driver is known to hang an encoder for good now and then (realtime class, video memory full), inside a call
    // that never returns. The program starts another one as soon as this one leaves.
    let beat = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let heard = beat.clone();
    std::thread::spawn(move || {
        let mut before = u32::MAX;
        loop {
            std::thread::sleep(Duration::from_secs(4));
            let now = heard.load(std::sync::atomic::Ordering::Relaxed);
            if now == before {
                eprintln!("n o codificador travou; saindo para recomeçar");
                std::process::exit(3);
            }
            before = now;
        }
    });
    loop {
        beat.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        clock.until(at(slot));
        // The newest image waits for the next instant when there is another one before it. A game near the clip's own pace
        // delivers two in one instant and none in the next: without this, one was thrown away and the other shown twice.
        let mut image = held.take();
        while let Ok(f) = pool.TryGetNextFrame() {
            let shown = f.SystemRelativeTime().map_or(0, |t| t.Duration);
            if let Some((_, old)) = next_pair(&mut image, &mut held, (shown, f)) {
                let _ = old.Close();
            }
        }
        let image = image.map(|i| i.1);
        while let Some((place, made)) = enc.collect(false)? {
            free.push(place);
            if let Some((time, video)) = made {
                send(time, &video)?;
            }
        }
        if let Some(f) = &image {
            if f.ContentSize().is_ok_and(|s| s != size) {
                return Err("a tela mudou de tamanho".into());
            }
        }
        if image.is_none() && last.is_none() {
            if began.elapsed() > Duration::from_secs(5) {
                return Err("nenhuma imagem da tela".into());
            }
            slot = slot_now() + 1;
            continue;
        }
        slots += 1;
        // A repeat only fills a short gap, when the card is not behind. With the screen still (a menu, the desktop) two images
        // a second are enough, and the card rests; each image carries its time, so a gap is just a longer image.
        if image.is_some() {
            new_at = slot;
        }
        let fill = free.len() > RING / 2 && slot - new_at < job.fps as i64 / 4;
        if image.is_some() || fill || slot - sent_at >= job.fps as i64 / 2 {
            if free.is_empty() {
                if let Some((place, made)) = enc.collect(true)? {
                    free.push(place);
                    if let Some((time, video)) = made {
                        send(time, &video)?;
                    }
                }
            }
            let place = free.pop().ok_or("fila")?;
            if let Some(f) = &image {
                let source: ID3D11Texture2D = f.Surface().and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>()).and_then(|a| a.GetInterface()).map_err(e("imagem"))?;
                match &scaler {
                    Some(s) => s.draw(&source, &ring[place]).map_err(e("redução"))?,
                    None => {
                        let all = D3D11_BOX { left: 0, top: 0, front: 0, right: job.w, bottom: job.h, back: 1 };
                        ctx.CopySubresourceRegion(&ring[place], 0, 0, 0, 0, &source, 0, Some(&all));
                    }
                }
                fresh += 1;
            } else if let Some(l) = last.filter(|l| *l != place) {
                ctx.CopyResource(&ring[place], &ring[l]);
            }
            let time = slot;
            let key = time >= key_at || std::mem::take(&mut enc.need_key);
            if key {
                key_at = slot.max(1) + job.fps as i64 * 2;
            }
            if let Err(why) = enc.send(place, job, time, key) {
                enc.lost(why)?;
                free.push(place);
            }
            last = Some(place);
            sent_at = slot;
        }
        if let Some(f) = image {
            let _ = f.Close();
        }
        if second.elapsed() >= Duration::from_secs(1) {
            eprintln!("s {slots} {fresh} {class}");
            // Windows may take it back. Refused at the start, it is not asked for again.
            if class == class_wanted {
                class = take_class(class_wanted);
            }
            (slots, fresh, second) = (0, 0, Instant::now());
        }
        // Late (the wait above took long): goes on from the present.
        slot = (slot + 1).max(slot_now());
    }
}

/// IVF: a tiny container FFmpeg reads, where each image carries its time (here, in units of 1/fps).
fn ivf_header(w: u32, h: u32, fps: u32) -> Vec<u8> {
    let mut b = b"DKIF".to_vec();
    b.extend(0u16.to_le_bytes());
    b.extend(32u16.to_le_bytes());
    b.extend(b"H264");
    b.extend((w as u16).to_le_bytes());
    b.extend((h as u16).to_le_bytes());
    b.extend(fps.to_le_bytes());
    b.extend(1u32.to_le_bytes());
    b.extend([0u8; 8]);
    b
}

fn ivf_frame(time: i64, video: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(video.len() + 12);
    b.extend((video.len() as u32).to_le_bytes());
    b.extend(time.to_le_bytes());
    b.extend(video);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ivf_layout() {
        let h = ivf_header(3440, 1440, 60);
        assert_eq!(h.len(), 32);
        assert_eq!(&h[8..12], b"H264");
        assert_eq!((h[16], h[20]), (60, 1));
        assert_eq!(ivf_frame(7, &[1, 2, 3]), [3, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3]);
    }

    #[test]
    fn job_survives_the_command_line() {
        let j = Job { monitor: 65537, fps: 60, w: 3440, h: 1440, bitrate: 29_000_000, zero: 123_456_789_012, may_realtime: true };
        let b = Job::read(&j.args()[1..]).unwrap();
        assert_eq!((b.monitor, b.w, b.zero, b.may_realtime), (65537, 3440, 123_456_789_012, true));
    }

    fn play(batches: &[&[(i64, &'static str)]]) -> Vec<&'static str> {
        let mut held = None;
        batches
            .iter()
            .map(|batch| {
                let mut now = held.take();
                for &(ms, f) in *batch {
                    next_pair(&mut now, &mut held, (ms * 10_000, f));
                }
                now.map_or("-", |n| n.1)
            })
            .collect()
    }

    #[test]
    fn uneven_images_all_get_in() {
        // Images arriving at each instant: two, none, one, three, none.
        assert_eq!(play(&[&[(0, "a"), (16, "b")], &[], &[(33, "c")], &[(40, "d"), (46, "e"), (52, "f")], &[]]), ["a", "b", "c", "e", "f"]);
    }

    #[test]
    fn a_moving_pointer_does_not_push_out_the_game() {
        // b' is b again, with the pointer elsewhere: a is waiting and must still be seen.
        assert_eq!(play(&[&[(0, "z"), (16, "a")], &[(33, "b"), (39, "b'")], &[]]), ["z", "a", "b'"]);
    }
}
