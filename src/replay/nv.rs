//! The screen straight into NVIDIA's encoder. Windows Graphics Capture hands over pictures without the card's realtime
//! class, and nothing here waits for the card: pictures queue up and come out compressed when it has a moment. On Hunt
//! with the card full that took the cost from 9.7% to 3.7% of the game's pictures (measured 27/12/2026), still at 60/s.

use super::encode::with_lengths;
use super::{Shared, Timer, Want};
use crate::nvenc::api::*;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering::*;
use std::sync::mpsc::SyncSender;
use windows::core::{factory, w, Interface};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::{Direct3D11::*, Graphics::Capture::*};

/// Pictures between Windows, the encoder and the one kept to repeat. The card takes up to 5 beats when it is full.
const POOL: i32 = 7;

struct Job {
    w: u32,
    h: u32,
    fps: u32,
    bitrate: u32,
}

struct Session(Direct3D11CaptureFramePool, GraphicsCaptureSession);
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.1.Close();
        let _ = self.0.Close();
    }
}

/// Films until told to stop. Err at the start = this PC needs the other way.
pub fn film(s: &Shared, want: &Want, adapter: &IDXGIAdapter1, screen: &DXGI_OUTPUT_DESC, size: &mut Option<(u32, u32)>, first: &mut Option<SyncSender<Result<Value, String>>>) -> Result<(), String> {
    let txt = |e: windows::core::Error| e.to_string();
    let r = screen.DesktopCoordinates;
    let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
    if unsafe { adapter.GetDesc1() }.map_err(txt)?.VendorId != 0x10DE {
        return Err("outra placa".into());
    }
    if size.unwrap_or_else(|| super::video_size(w, h, want.height)) != (w, h) {
        return Err("vídeo de outro tamanho".into());
    }
    let job = Job { w, h, fps: s.fps as u32, bitrate: want.bitrate.min(u32::MAX as u64) as u32 };
    unsafe {
        let mut d = None;
        D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut d), None, None).map_err(txt)?;
        let dev = d.ok_or("sem dispositivo")?;
        let _ = dev.cast::<ID3D11Multithread>().map_err(txt)?.SetMultithreadProtected(true);
        let mut enc = Encoder::new(&dev, &job)?;
        let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().and_then(|f| f.CreateForMonitor(screen.Monitor)).map_err(txt)?;
        let there: IDirect3DDevice = dev.cast::<IDXGIDevice>().and_then(|d| CreateDirect3D11DeviceFromDXGIDevice(&d)).and_then(|d| d.cast()).map_err(txt)?;
        let full = item.Size().map_err(txt)?;
        if (full.Width as u32, full.Height as u32) != (w, h) {
            return Err("tamanho diferente".into());
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&there, DirectXPixelFormat::B8G8R8A8UIntNormalized, POOL, full).map_err(txt)?;
        let session = pool.CreateCaptureSession(&item).map_err(txt)?;
        let session = Session(pool, session);
        // Windows 10 cannot leave out the yellow frame around the screen.
        session.1.SetIsBorderRequired(false).map_err(txt)?;
        // Slightly under a beat, so none is missed; pictures that would not be used are not even made.
        let _ = session.1.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000_000 / s.fps * 7 / 10 });
        session.1.StartCapture().map_err(txt)?;
        *size = Some((w, h));
        let mut task = 0;
        let _ = AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task);
        let timer = Timer::new().map_err(txt)?;
        // Place in the encoder of each surface Windows uses, and what is on its way.
        let mut known: Vec<(ID3D11Texture2D, usize)> = vec![];
        let mut inside: Vec<(usize, Direct3D11CaptureFrame)> = vec![];
        let mut newest: Option<(usize, Direct3D11CaptureFrame)> = None;
        let (mut last_key, mut last_sent) = (i64::MIN / 2, i64::MIN / 2);
        let mut slot = s.slot(super::now()) + 1;
        let began = std::time::Instant::now();
        while !s.stop.load(Relaxed) {
            timer.until(s.start_of(slot));
            slot = slot.max(s.slot(super::now()));
            while let Some((place, made)) = enc.collect(false)? {
                inside.retain(|i| i.0 != place || { let _ = i.1.Close(); false });
                if let Some((at, video, key)) = made {
                    keep(s, first, &job, at, key, &video)?;
                }
            }
            if first.is_some() && began.elapsed().as_secs() > 6 {
                return Err("nenhuma imagem".into());
            }
            let mut frame: Option<Direct3D11CaptureFrame> = None;
            // One surface always stays with Windows.
            if inside.len() + 2 < POOL as usize {
                while let Ok(f) = session.0.TryGetNextFrame() {
                    if let Some(old) = frame.replace(f) {
                        let _ = old.Close();
                    }
                }
            } else {
                s.late.fetch_add(1, Relaxed);
            }
            let place = match &frame {
                Some(f) => {
                    let c = f.ContentSize().map_err(txt)?;
                    if (c.Width, c.Height) != (full.Width, full.Height) {
                        return Err("a tela mudou de tamanho".into());
                    }
                    let t: ID3D11Texture2D = f.Surface().and_then(|x| x.cast::<IDirect3DDxgiInterfaceAccess>()).and_then(|x| x.GetInterface()).map_err(txt)?;
                    match known.iter().find(|k| k.0 == t) {
                        Some(k) => Some(k.1),
                        None if known.len() > 16 => return Err("superfícies demais".into()),
                        None => {
                            let p = enc.add(&job, &t)?;
                            known.push((t, p));
                            Some(p)
                        }
                    }
                }
                // A still screen: the same picture twice a second.
                None => newest.as_ref().map(|n| n.0).filter(|p| slot - last_sent >= s.fps / 2 && !enc.busy.iter().any(|b| b.0 == *p)),
            };
            if let Some(place) = place {
                let key = slot - last_key >= s.fps || enc.need_key;
                enc.send(place, &job, slot, key)?;
                enc.need_key &= !key;
                last_sent = slot;
                if key {
                    last_key = slot;
                }
                if let Some(f) = frame {
                    // The one before can go once compressed; this one stays, to be repeated.
                    if let Some(old) = newest.replace((place, f)) {
                        if enc.busy.iter().any(|b| b.0 == old.0) {
                            inside.push(old);
                        } else {
                            let _ = old.1.Close();
                        }
                    }
                }
            }
            slot += 1;
        }
        while enc.collect(true)?.is_some() {}
        Ok(())
    }
}

/// Puts a compressed picture where clips and recordings take them from.
fn keep(s: &Shared, first: &mut Option<SyncSender<Result<Value, String>>>, job: &Job, slot: i64, key: bool, video: &[u8]) -> Result<(), String> {
    let mut b = vec![];
    let headers = with_lengths(video, &mut b);
    if key {
        if let (Some(sps), Some(pps), Ok(mut f)) = (headers.iter().find(|u| u[0] & 31 == 7), headers.iter().find(|u| u[0] & 31 == 8), s.format.lock()) {
            (f.width, f.height, f.sps, f.pps, f.colour) = (job.w, job.h, sps.clone(), pps.clone(), [1, 13, 5]);
            s.described.store(true, Release);
        }
    }
    let mut st = s.store.lock().map_err(|_| "guardado perdido")?;
    if st.push_video(slot, key, &b).is_err() {
        super::note("sem espaço em disco para guardar os últimos segundos");
        return Err("disco cheio".into());
    }
    let from = slot - s.keep.load(Relaxed) * s.fps;
    st.trim(from, s.audio_at(from) - super::mp4::AUDIO_RATE as i64 * 2);
    drop(st);
    s.pictures.fetch_add(1, Relaxed);
    s.done.store(slot, Release);
    // Only now is it known to work.
    if let Some(f) = first.take() {
        let _ = f.send(Ok(json!({"ev":"ready","ok":true,"width":job.w,"height":job.h,"encoder":"NVIDIA"})));
    }
    Ok(())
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
    unsafe fn new(dev: &ID3D11Device, job: &Job) -> Result<Encoder, String> {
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
        let e = Encoder { f, h, places: vec![], busy: VecDeque::new(), lost_in_a_row: 0, need_key: false, skip_to_key: true };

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

        Ok(e)
    }

    unsafe fn add(&mut self, job: &Job, t: &ID3D11Texture2D) -> Result<usize, String> {
        let e = self;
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
        
        Ok(e.places.len() - 1)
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
    unsafe fn collect(&mut self, wait: bool) -> Result<Option<(usize, Option<(i64, Vec<u8>, bool)>)>, String> {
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
            (!self.skip_to_key).then_some((time, video, key))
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
            super::note(&format!("imagem perdida: {why}"));
        }
        if self.lost_in_a_row > 30 { Err(why) } else { Ok(()) }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            for _ in 0..self.busy.len() {
                let _ = self.collect(true);
            }
            for (texture, out, ready) in std::mem::take(&mut self.places) {
                let mut v: NV_ENC_EVENT_PARAMS = blank();
                v.version = NV_ENC_EVENT_PARAMS_VER;
                v.completionEvent = ready.0;
                self.f.nvEncUnregisterAsyncEvent.map(|f| f(self.h, &mut v));
                self.f.nvEncUnregisterResource.map(|f| f(self.h, texture));
                self.f.nvEncDestroyBitstreamBuffer.map(|f| f(self.h, out));
                let _ = windows::Win32::Foundation::CloseHandle(ready);
            }
            self.f.nvEncDestroyEncoder.map(|f| f(self.h));
        }
    }
}
