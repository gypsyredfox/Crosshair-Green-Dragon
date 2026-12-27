//! H.264 through the encoder the card's driver registers in Windows (Media Foundation): for cards and versions of
//! Windows that do not offer theirs through Direct3D 12 (AMD, older Intel, Windows 10).

use super::encode::{with_lengths, Encoder, Settings};
use super::paint::Finished;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::core::{Interface, Result, GUID};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::VARIANT;

/// Pictures inside the encoder at most, and one more texture for the next.
const INSIDE: usize = 4;

pub struct Media {
    activate: IMFActivate,
    drained: bool,
    encoder: IMFTransform,
    events: IMFMediaEventGenerator,
    api: Option<ICodecAPI>,
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
    copied: Finished,
    _manager: IMFDXGIDeviceManager,
    /// Pictures the painter fills, as each side sees them.
    painted: Vec<(ID3D12Resource, ID3D11Texture2D)>,
    /// The encoder reads from these, in turns.
    ring: Vec<ID3D11Texture2D>,
    fps: i64,
    sent: usize,
    received: usize,
    wanted: usize,
    /// The encoder brings its own memory for what it makes.
    own_output: bool,
    room: u32,
    sps: Vec<u8>,
    pps: Vec<u8>,
    out: Vec<u8>,
}
unsafe impl Send for Media {}

fn pair(a: u32, b: u32) -> u64 {
    (a as u64) << 32 | b as u64
}

impl Media {
    pub fn new(adapter: &IDXGIAdapter1, s: &Settings) -> Result<Media> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            // Only encoders of the card that shows the screen.
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or(E_FAIL)?;
            let luid = adapter.GetDesc1()?.AdapterLuid;
            attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &std::mem::transmute::<LUID, [u8; 8]>(luid))?;
            let to = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let (mut list, mut n) = (std::ptr::null_mut(), 0);
            MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&to), &attrs, &mut list, &mut n)?;
            let found: Vec<IMFActivate> = (0..n as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
            CoTaskMemFree(Some(list as _));
            let mut last = windows::core::Error::from(DXGI_ERROR_UNSUPPORTED);
            for a in found {
                match Media::with(&a, adapter, s) {
                    Ok(m) => return Ok(m),
                    Err(e) => {
                        super::note(&format!("codificador do driver recusou {}x{} a {}: {e}", s.width, s.height, s.fps));
                        let _ = a.ShutdownObject();
                        last = DXGI_ERROR_UNSUPPORTED.into();
                    }
                }
            }
            Err(last)
        }
    }

    unsafe fn with(activate: &IMFActivate, adapter: &IDXGIAdapter1, s: &Settings) -> Result<Media> {
        let (mut device, mut context) = (None, None);
        D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut context))?;
        let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.ok_or(E_FAIL)?, context.ok_or(E_FAIL)?);
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.ok_or(E_FAIL)?;
        manager.ResetDevice(&device, token)?;

        let encoder: IMFTransform = activate.ActivateObject()?;
        let a = encoder.GetAttributes()?;
        a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
        encoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        let api = encoder.cast::<ICodecAPI>().ok();
        let peak = (s.bitrate * 3 / 2).min(u32::MAX as u64) as u32;
        // Not every driver knows every setting: each one it takes is a gain.
        for (what, v) in [
            (CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32)),
            (CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(s.bitrate as u32)),
            (CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(peak)),
            (CODECAPI_AVEncMPVGOPSize, VARIANT::from(s.fps)),
            (CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32)),
            (CODECAPI_AVLowLatencyMode, VARIANT::from(true)),
        ] {
            if let Some(api) = &api {
                let _ = api.SetValue(&what, &v);
            }
        }
        let kind = |sub: &GUID| -> Result<IMFMediaType> {
            let m = MFCreateMediaType()?;
            m.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            m.SetGUID(&MF_MT_SUBTYPE, sub)?;
            m.SetUINT64(&MF_MT_FRAME_SIZE, pair(s.width, s.height))?;
            m.SetUINT64(&MF_MT_FRAME_RATE, pair(s.fps, 1))?;
            m.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            m.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            m.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            m.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            m.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            m.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            Ok(m)
        };
        let to = kind(&MFVideoFormat_H264)?;
        to.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate as u32)?;
        to.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        encoder.SetOutputType(0, &to, 0)?;
        encoder.SetInputType(0, &kind(&MFVideoFormat_NV12)?, 0)?;
        let info = encoder.GetOutputStreamInfo(0)?;
        let ring = (0..=INSIDE).map(|_| texture(&device, s.width, s.height, D3D11_BIND_RENDER_TARGET.0 as u32, 0)).collect::<Result<_>>()?;
        let mut m = Media {
            activate: activate.clone(),
            drained: false,
            events: encoder.cast()?,
            api,
            copied: Finished::new(&device.cast()?)?,
            context: context.cast()?,
            device,
            _manager: manager,
            painted: vec![],
            ring,
            fps: s.fps as i64,
            sent: 0,
            received: 0,
            wanted: 0,
            own_output: info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0,
            room: info.cbSize.max(s.width * s.height),
            sps: vec![],
            pps: vec![],
            out: vec![],
            encoder,
        };
        // Many drivers have the headers ready here; the others send them with the first picture.
        if let Ok(t) = m.encoder.GetOutputCurrentType(0) {
            if let Ok(n) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                let mut b = vec![0; n as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).is_ok() {
                    let h = with_lengths(&b, &mut vec![]);
                    m.keep_headers(h);
                }
            }
        }
        m.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        m.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok(m)
    }

    fn keep_headers(&mut self, h: Vec<Vec<u8>>) {
        for u in h {
            let place = if u[0] & 31 == 7 { &mut self.sps } else { &mut self.pps };
            *place = u;
        }
    }

    /// Handles what the encoder has to say, without waiting for more.
    fn listen(&mut self, each: &mut dyn FnMut(i64, bool, &[u8])) -> Result<()> {
        loop {
            let e = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                e => e?,
            };
            match MF_EVENT_TYPE(unsafe { e.GetType()? } as i32) {
                t if t == METransformNeedInput => self.wanted += 1,
                t if t == METransformHaveOutput => self.collect(each)?,
                t if t == METransformDrainComplete => self.drained = true,
                t if t == MEError => return Err(unsafe { e.GetStatus()? }.into()),
                _ => {}
            }
        }
    }

    fn collect(&mut self, each: &mut dyn FnMut(i64, bool, &[u8])) -> Result<()> {
        unsafe {
            let mine = if self.own_output {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.room)?)?;
                Some(s)
            };
            let mut o = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(mine), ..Default::default() }];
            let r = self.encoder.ProcessOutput(0, &mut o, &mut 0);
            let sample = ManuallyDrop::take(&mut o[0].pSample);
            drop(ManuallyDrop::take(&mut o[0].pEvents));
            match r {
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => return self.encoder.SetOutputType(0, &self.encoder.GetOutputAvailableType(0, 0)?, 0),
                r => r?,
            }
            let sample = sample.ok_or(E_FAIL)?;
            let slot = (sample.GetSampleTime()? * self.fps + 5_000_000).div_euclid(10_000_000);
            let b = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut n) = (std::ptr::null_mut(), 0);
            b.Lock(&mut p, None, Some(&mut n))?;
            self.out.clear();
            let headers = with_lengths(std::slice::from_raw_parts(p, n as usize), &mut self.out);
            b.Unlock()?;
            self.keep_headers(headers);
            self.received += 1;
            if !self.out.is_empty() {
                each(slot, has_key(&self.out), &self.out);
            }
            Ok(())
        }
    }
}

/// Whether a picture (units with lengths in front) can be shown without the ones before it.
fn has_key(b: &[u8]) -> bool {
    let mut at = 0;
    while at + 4 < b.len() {
        if b[at + 4] & 31 == 5 {
            return true;
        }
        at += 4 + u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    }
    false
}

fn texture(d: &ID3D11Device, w: u32, h: u32, bind: u32, misc: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC { Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: bind, CPUAccessFlags: 0, MiscFlags: misc };
    let mut t = None;
    unsafe { d.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.ok_or_else(|| E_FAIL.into())
}

impl Encoder for Media {
    fn headers(&self) -> (Vec<u8>, Vec<u8>) {
        (self.sps.clone(), self.pps.clone())
    }
    fn name(&self) -> &'static str {
        "Media Foundation"
    }

    fn surface(&mut self, dev: &ID3D12Device, w: u32, h: u32) -> Result<ID3D12Resource> {
        let bind = D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_UNORDERED_ACCESS.0;
        let t = texture(&self.device, w, h, bind as u32, (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32)?;
        let mut r: Option<ID3D12Resource> = None;
        unsafe {
            let handle = t.cast::<IDXGIResource1>()?.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0, None)?;
            let e = dev.OpenSharedHandle(handle, &mut r);
            let _ = CloseHandle(handle);
            e?;
        }
        let r = r.ok_or(E_FAIL)?;
        self.painted.push((r.clone(), t));
        Ok(r)
    }

    fn encode(&mut self, picture: &ID3D12Resource, slot: i64, key: bool, each: &mut dyn FnMut(i64, bool, &[u8])) -> Result<()> {
        // What was made since the last picture, then a place for this one.
        let began = Instant::now();
        loop {
            self.listen(each)?;
            if self.wanted > 0 && self.sent - self.received < INSIDE {
                break;
            }
            if began.elapsed() > Duration::from_secs(3) {
                return Err(DXGI_ERROR_DEVICE_HUNG.into());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        unsafe {
            let from = &self.painted.iter().find(|p| p.0 == *picture).ok_or(E_FAIL)?.1;
            let to = &self.ring[self.sent % self.ring.len()];
            self.context.CopyResource(to, from);
            self.copied.settle(&self.context)?;
            let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, to, 0, false)?;
            b.SetCurrentLength(b.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&b)?;
            sample.SetSampleTime(slot * 10_000_000 / self.fps)?;
            sample.SetSampleDuration(10_000_000 / self.fps)?;
            if let (true, Some(api)) = (key, &self.api) {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
            self.encoder.ProcessInput(0, &sample, 0)?;
        }
        self.wanted -= 1;
        self.sent += 1;
        self.listen(each)
    }
}
impl Drop for Media {
    fn drop(&mut self) {
        unsafe {
            // Told to finish, and given the time for it: some drivers crash when they are cut in the middle of a picture.
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            let began = Instant::now();
            while !self.drained && began.elapsed() < Duration::from_millis(500) {
                if self.listen(&mut |_, _, _| {}).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_pictures_are_recognised() {
        assert!(has_key(&[0, 0, 0, 1, 0x65]));
        assert!(!has_key(&[0, 0, 0, 2, 0x41, 9]));
        assert!(has_key(&[0, 0, 0, 2, 0x41, 9, 0, 0, 0, 1, 0x65]));
        assert!(!has_key(&[]));
    }
}
