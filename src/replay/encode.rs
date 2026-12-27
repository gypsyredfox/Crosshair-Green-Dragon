//! H.264 on the card's own video encoder, through Direct3D 12: part of Windows, nothing to download, the same code for
//! every make. The encoder is a separate circuit; the game's drawing does not pass through it.

use super::h264;
use super::paint::{Picture, borrowed, buffer, heap, readable, transition, Fence};
use std::mem::{size_of, size_of_val};
use windows::core::{Interface, Result, BOOL};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;

pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u64,
    /// Goes straight to the driver's own encoder (for tests).
    pub media: bool,
    pub media_foundation: bool,
}

/// Something that turns NV12 pictures into H.264.
pub trait Encoder: Send {
    /// Compresses one picture, already painted, for a slot of the video. `each` receives what is ready, this one or
    /// earlier ones, in order: slot, whether it starts a group, and its units with their length in front, as in MP4.
    fn encode(&mut self, picture: &Picture, slot: i64, key: bool, each: &mut dyn FnMut(i64, bool, &[u8])) -> Result<()>;
    /// Sequence and picture headers; empty until known.
    fn headers(&self) -> (Vec<u8>, Vec<u8>);
    fn name(&self) -> &'static str;
    /// A picture this encoder can read and the painter can paint.
    fn surface(&mut self, w: u32, h: u32) -> Result<Picture>;
}

/// The two ways to the card's encoder, best first. Straight through Direct3D 12 on NVIDIA, where it was checked; on the
/// others the driver's own comes first, because it also writes the headers. `other` = the first one failed while running.
pub fn best(dev: Option<&ID3D12Device>, screen: &super::screen::Screen, adapter: &IDXGIAdapter1, s: &Settings, other: bool) -> Result<Box<dyn Encoder>> {
    const NVIDIA: u32 = 0x10DE;
    let direct = || Direct::new(dev.ok_or(DXGI_ERROR_UNSUPPORTED)?, s).map(|e| Box::new(e) as Box<dyn Encoder>);
    let media = || if s.media_foundation { super::media::Media::new(screen, adapter, s).map(|e| Box::new(e) as Box<dyn Encoder>) } else { Err(DXGI_ERROR_UNSUPPORTED.into()) };
    let nvidia = unsafe { adapter.GetDesc1() }.is_ok_and(|d| d.VendorId == NVIDIA);
    if (nvidia && !s.media) != other { direct().or_else(|_| media()) } else { media().or_else(|_| direct()) }
}

const CODEC: D3D12_VIDEO_ENCODER_CODEC = D3D12_VIDEO_ENCODER_CODEC_H264;

/// The descriptions the encoder wants repeated in every call, at fixed addresses.
struct Desc {
    profile: D3D12_VIDEO_ENCODER_PROFILE_H264,
    level: D3D12_VIDEO_ENCODER_LEVELS_H264,
    codec: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264,
    gop: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264,
    vbr: D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR,
    size: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC,
    fps: u32,
}

impl Desc {
    fn profile(&self) -> D3D12_VIDEO_ENCODER_PROFILE_DESC {
        D3D12_VIDEO_ENCODER_PROFILE_DESC { DataSize: size_of::<D3D12_VIDEO_ENCODER_PROFILE_H264>() as u32, Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 { pH264Profile: &self.profile as *const _ as *mut _ } }
    }
    fn level(&self) -> D3D12_VIDEO_ENCODER_LEVEL_SETTING {
        D3D12_VIDEO_ENCODER_LEVEL_SETTING { DataSize: size_of::<D3D12_VIDEO_ENCODER_LEVELS_H264>() as u32, Anonymous: D3D12_VIDEO_ENCODER_LEVEL_SETTING_0 { pH264LevelSetting: &self.level as *const _ as *mut _ } }
    }
    fn codec(&self) -> D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION {
        D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION { DataSize: size_of::<D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264>() as u32, Anonymous: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_0 { pH264Config: &self.codec as *const _ as *mut _ } }
    }
    fn gop(&self) -> D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE {
        D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE { DataSize: size_of::<D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264>() as u32, Anonymous: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_0 { pH264GroupOfPictures: &self.gop as *const _ as *mut _ } }
    }
    fn rate(&self) -> D3D12_VIDEO_ENCODER_RATE_CONTROL {
        D3D12_VIDEO_ENCODER_RATE_CONTROL {
            Mode: D3D12_VIDEO_ENCODER_RATE_CONTROL_MODE_VBR,
            Flags: D3D12_VIDEO_ENCODER_RATE_CONTROL_FLAG_NONE,
            ConfigParams: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS { DataSize: size_of::<D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR>() as u32, Anonymous: D3D12_VIDEO_ENCODER_RATE_CONTROL_CONFIGURATION_PARAMS_0 { pConfiguration_VBR: &self.vbr } },
            TargetFrameRate: DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 },
        }
    }
}

pub struct Direct {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    encoder: ID3D12VideoEncoder,
    heap: ID3D12VideoEncoderHeap,
    allocator: ID3D12CommandAllocator,
    list: ID3D12VideoEncodeCommandList2,
    fence: Fence,
    d: Box<Desc>,
    /// The previous picture as the player will see it, and the one being made. One texture with two layers, or two.
    kept: Vec<ID3D12Resource>,
    layers: bool,
    side: usize,
    bits: ID3D12Resource,
    bits_size: u64,
    raw_info: ID3D12Resource,
    info: ID3D12Resource,
    count: u32,
    idr: u32,
    sps: Vec<u8>,
    pps: Vec<u8>,
    out: Vec<u8>,
}
unsafe impl Send for Direct {}

fn ask<T>(v: &ID3D12VideoDevice3, what: D3D12_FEATURE_VIDEO, q: &mut T) -> Result<()> {
    unsafe { v.CheckFeatureSupport(what, q as *mut T as _, size_of::<T>() as u32) }
}

fn level_code(l: u32) -> D3D12_VIDEO_ENCODER_LEVELS_H264 {
    match l {
        31 => D3D12_VIDEO_ENCODER_LEVELS_H264_31,
        32 => D3D12_VIDEO_ENCODER_LEVELS_H264_32,
        40 => D3D12_VIDEO_ENCODER_LEVELS_H264_4,
        41 => D3D12_VIDEO_ENCODER_LEVELS_H264_41,
        42 => D3D12_VIDEO_ENCODER_LEVELS_H264_42,
        50 => D3D12_VIDEO_ENCODER_LEVELS_H264_5,
        51 => D3D12_VIDEO_ENCODER_LEVELS_H264_51,
        _ => D3D12_VIDEO_ENCODER_LEVELS_H264_52,
    }
}

impl Direct {
    pub fn new(dev: &ID3D12Device, s: &Settings) -> Result<Direct> {
        let no = || windows::core::Error::from(DXGI_ERROR_UNSUPPORTED);
        unsafe {
            let v: ID3D12VideoDevice3 = dev.cast()?;
            let mut q = D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC { NodeIndex: 0, Codec: CODEC, IsSupported: BOOL(0) };
            ask(&v, D3D12_FEATURE_VIDEO_ENCODER_CODEC, &mut q)?;
            if !q.IsSupported.as_bool() {
                return Err(no());
            }
            let level = h264::level(s.width, s.height, s.fps, s.bitrate * 3 / 2);
            let peak = s.bitrate * 3 / 2;
            let mut d = Box::new(Desc {
                profile: D3D12_VIDEO_ENCODER_PROFILE_H264_HIGH,
                level: level_code(level),
                codec: Default::default(),
                gop: D3D12_VIDEO_ENCODER_SEQUENCE_GOP_STRUCTURE_H264 { GOPLength: s.fps, PPicturePeriod: 1, pic_order_cnt_type: 2, log2_max_frame_num_minus4: (h264::LOG2_FRAME_NUM - 4) as u8, log2_max_pic_order_cnt_lsb_minus4: 0 },
                vbr: D3D12_VIDEO_ENCODER_RATE_CONTROL_VBR { TargetAvgBitRate: s.bitrate, PeakBitRate: peak, VBVCapacity: peak, InitialVBVFullness: peak * 3 / 4, ..Default::default() },
                size: D3D12_VIDEO_ENCODER_PICTURE_RESOLUTION_DESC { Width: s.width.next_multiple_of(16), Height: s.height.next_multiple_of(16) },
                fps: s.fps,
            });
            // The tools this card has for the profile: they decide the picture header too.
            let mut tools = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264::default();
            let mut q = D3D12_FEATURE_DATA_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT {
                NodeIndex: 0,
                Codec: CODEC,
                Profile: d.profile(),
                IsSupported: BOOL(0),
                CodecSupportLimits: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT { DataSize: size_of_val(&tools) as u32, Anonymous: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_0 { pH264Support: &mut tools } },
            };
            ask(&v, D3D12_FEATURE_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT, &mut q)?;
            if !q.IsSupported.as_bool() {
                return Err(no());
            }
            let has = |f: D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAGS| tools.SupportFlags.0 & f.0 != 0;
            let cabac = has(D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_CABAC_ENCODING_SUPPORT);
            let t8 = has(D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_SUPPORT_H264_FLAG_ADAPTIVE_8x8_TRANSFORM_ENCODING_SUPPORT);
            let mut flags = 0;
            if cabac {
                flags |= D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_ENABLE_CABAC_ENCODING.0;
            }
            if t8 {
                flags |= D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAG_USE_ADAPTIVE_8x8_TRANSFORM.0;
            }
            d.codec.ConfigurationFlags = D3D12_VIDEO_ENCODER_CODEC_CONFIGURATION_H264_FLAGS(flags);
            // Everything together, on this card, at this size.
            let (mut p, mut l) = (d.profile, d.level);
            let mut limits = D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOLUTION_SUPPORT_LIMITS::default();
            let mut q = D3D12_FEATURE_DATA_VIDEO_ENCODER_SUPPORT {
                Codec: CODEC,
                InputFormat: DXGI_FORMAT_NV12,
                CodecConfiguration: d.codec(),
                CodecGopSequence: d.gop(),
                RateControl: d.rate(),
                IntraRefresh: D3D12_VIDEO_ENCODER_INTRA_REFRESH_MODE_NONE,
                SubregionFrameEncoding: D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
                ResolutionsListCount: 1,
                pResolutionList: &d.size,
                MaxReferenceFramesInDPB: 1,
                SuggestedProfile: D3D12_VIDEO_ENCODER_PROFILE_DESC { DataSize: size_of_val(&p) as u32, Anonymous: D3D12_VIDEO_ENCODER_PROFILE_DESC_0 { pH264Profile: &mut p } },
                SuggestedLevel: D3D12_VIDEO_ENCODER_LEVEL_SETTING { DataSize: size_of_val(&l) as u32, Anonymous: D3D12_VIDEO_ENCODER_LEVEL_SETTING_0 { pH264LevelSetting: &mut l } },
                pResolutionDependentSupport: &mut limits,
                ..Default::default()
            };
            ask(&v, D3D12_FEATURE_VIDEO_ENCODER_SUPPORT, &mut q)?;
            if q.SupportFlags.0 & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_GENERAL_SUPPORT_OK.0 == 0 {
                super::note(&format!("codificador D3D12 recusou {}x{} a {}: {:#x}", s.width, s.height, s.fps, q.ValidationFlags.0));
                return Err(no());
            }
            let layers = q.SupportFlags.0 & D3D12_VIDEO_ENCODER_SUPPORT_FLAG_RECONSTRUCTED_FRAMES_REQUIRE_TEXTURE_ARRAYS.0 != 0;
            let mut need = D3D12_FEATURE_DATA_VIDEO_ENCODER_RESOURCE_REQUIREMENTS { Codec: CODEC, Profile: d.profile(), InputFormat: DXGI_FORMAT_NV12, PictureTargetResolution: d.size, ..Default::default() };
            ask(&v, D3D12_FEATURE_VIDEO_ENCODER_RESOURCE_REQUIREMENTS, &mut need)?;
            let encoder: ID3D12VideoEncoder = v.CreateVideoEncoder(&D3D12_VIDEO_ENCODER_DESC {
                EncodeCodec: CODEC,
                EncodeProfile: d.profile(),
                InputFormat: DXGI_FORMAT_NV12,
                CodecConfiguration: d.codec(),
                MaxMotionEstimationPrecision: D3D12_VIDEO_ENCODER_MOTION_ESTIMATION_PRECISION_MODE_MAXIMUM,
                ..Default::default()
            })?;
            let room: ID3D12VideoEncoderHeap = v.CreateVideoEncoderHeap(&D3D12_VIDEO_ENCODER_HEAP_DESC { EncodeCodec: CODEC, EncodeProfile: d.profile(), EncodeLevel: d.level(), ResolutionsListCount: 1, pResolutionList: &d.size, ..Default::default() })?;
            let ty = D3D12_COMMAND_LIST_TYPE_VIDEO_ENCODE;
            let queue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: ty, Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0, ..Default::default() })?;
            let allocator: ID3D12CommandAllocator = dev.CreateCommandAllocator(ty)?;
            let list: ID3D12VideoEncodeCommandList2 = dev.CreateCommandList(0, ty, &allocator, None)?;
            list.Close()?;
            let only = D3D12_RESOURCE_FLAGS(D3D12_RESOURCE_FLAG_VIDEO_ENCODE_REFERENCE_ONLY.0 | D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0);
            let keep = |n| super::paint::texture(dev, d.size.Width, d.size.Height, n, only, false);
            let kept = if layers { vec![keep(2)?] } else { vec![keep(1)?, keep(1)?] };
            // Half of the raw picture: far more than any picture at these rates.
            let bits_size = (d.size.Width as u64 * d.size.Height as u64 * 3 / 4).next_multiple_of(65536);
            Ok(Direct {
                dev: dev.clone(),
                queue,
                encoder,
                heap: room,
                allocator,
                list,
                fence: Fence::new(dev)?,
                kept,
                layers,
                side: 0,
                bits: buffer(dev, readable(dev), bits_size)?,
                bits_size,
                raw_info: buffer(dev, heap(D3D12_HEAP_TYPE_DEFAULT), need.MaxEncoderOutputMetadataBufferSize as u64)?,
                info: buffer(dev, readable(dev), 4096)?,
                count: 0,
                idr: 0,
                sps: h264::sps(s.width, s.height, s.fps, level),
                pps: h264::pps(cabac, t8),
                out: vec![],
                d,
            })
        }
    }

    fn kept(&self, side: usize) -> (&ID3D12Resource, u32) {
        if self.layers {
            (&self.kept[0], side as u32)
        } else {
            (&self.kept[side], 0)
        }
    }
}

impl Encoder for Direct {
    fn headers(&self) -> (Vec<u8>, Vec<u8>) {
        (self.sps.clone(), self.pps.clone())
    }
    fn name(&self) -> &'static str {
        "Direct3D 12"
    }
    fn surface(&mut self, _: u32, _: u32) -> Result<Picture> {
        super::paint::texture(&self.dev, self.d.size.Width, self.d.size.Height, 1, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, false).map(Picture::Twelve)
    }

    fn encode(&mut self, picture: &Picture, slot: i64, key: bool, each: &mut dyn FnMut(i64, bool, &[u8])) -> Result<()> {
        let Picture::Twelve(picture) = picture else { return Err(DXGI_ERROR_UNSUPPORTED.into()) };
        let key = key || self.count == 0;
        if key {
            self.count = 0;
            self.idr = (self.idr + 1) & 0xFFFF;
        }
        let (now, before) = (self.side, self.side ^ 1);
        let n = self.count;
        unsafe {
            let mut list0 = [0u32];
            let mut refs = [D3D12_VIDEO_ENCODER_REFERENCE_PICTURE_DESCRIPTOR_H264 { ReconstructedPictureResourceIndex: 0, PictureOrderCountNumber: n.saturating_sub(1) * 2, FrameDecodingOrderNumber: n.saturating_sub(1), ..Default::default() }];
            let mut pic = D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_H264 {
                FrameType: if key { D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_IDR_FRAME } else { D3D12_VIDEO_ENCODER_FRAME_TYPE_H264_P_FRAME },
                idr_pic_id: self.idr,
                PictureOrderCountNumber: n * 2,
                FrameDecodingOrderNumber: n,
                ..Default::default()
            };
            let (kept_res, kept_sub) = self.kept(before);
            let mut ref_res = [Some(kept_res.clone())];
            let mut ref_sub = [kept_sub];
            let mut references = D3D12_VIDEO_ENCODE_REFERENCE_FRAMES::default();
            if !key {
                pic.List0ReferenceFramesCount = 1;
                pic.pList0ReferenceFrames = list0.as_mut_ptr();
                pic.ReferenceFramesReconPictureDescriptorsCount = 1;
                pic.pReferenceFramesReconPictureDescriptors = refs.as_mut_ptr();
                references = D3D12_VIDEO_ENCODE_REFERENCE_FRAMES { NumTexture2Ds: 1, ppTexture2Ds: ref_res.as_mut_ptr(), pSubresources: if self.layers { ref_sub.as_mut_ptr() } else { std::ptr::null_mut() } };
            }
            let (made, made_sub) = self.kept(now);
            let input = D3D12_VIDEO_ENCODER_ENCODEFRAME_INPUT_ARGUMENTS {
                SequenceControlDesc: D3D12_VIDEO_ENCODER_SEQUENCE_CONTROL_DESC {
                    RateControl: self.d.rate(),
                    PictureTargetResolution: self.d.size,
                    SelectedLayoutMode: D3D12_VIDEO_ENCODER_FRAME_SUBREGION_LAYOUT_MODE_FULL_FRAME,
                    CodecGopSequence: self.d.gop(),
                    ..Default::default()
                },
                PictureControlDesc: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_DESC {
                    Flags: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_FLAG_USED_AS_REFERENCE_PICTURE,
                    PictureControlCodecData: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA { DataSize: size_of_val(&pic) as u32, Anonymous: D3D12_VIDEO_ENCODER_PICTURE_CONTROL_CODEC_DATA_0 { pH264PicData: &mut pic } },
                    ReferenceFrames: references,
                    ..Default::default()
                },
                pInputFrame: borrowed(picture),
                ..Default::default()
            };
            let at = |r: &ID3D12Resource| D3D12_VIDEO_ENCODER_ENCODE_OPERATION_METADATA_BUFFER { pBuffer: borrowed(r), Offset: 0 };
            let output = D3D12_VIDEO_ENCODER_ENCODEFRAME_OUTPUT_ARGUMENTS {
                Bitstream: D3D12_VIDEO_ENCODER_COMPRESSED_BITSTREAM { pBuffer: borrowed(&self.bits), FrameStartOffset: 0 },
                ReconstructedPicture: D3D12_VIDEO_ENCODER_RECONSTRUCTED_PICTURE { pReconstructedPicture: borrowed(made), ReconstructedPictureSubresource: made_sub },
                EncoderOutputMetadata: at(&self.raw_info),
            };
            let (common, read, write) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_VIDEO_ENCODE_READ, D3D12_RESOURCE_STATE_VIDEO_ENCODE_WRITE);
            let all = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
            let mut moves: Vec<(&ID3D12Resource, u32, D3D12_RESOURCE_STATES)> = vec![(picture, all, read), (&self.raw_info, all, write), (&self.info, all, write), (&self.bits, all, write)];
            if self.layers {
                // Layer and plane: brightness first, then colour.
                for plane in 0..2 {
                    moves.push((made, made_sub + plane * 2, write));
                    moves.push((made, kept_sub + plane * 2, read));
                }
            } else {
                moves.push((made, all, write));
                if !key {
                    moves.push((kept_res, all, read));
                }
            }
            let l = &self.list;
            self.allocator.Reset()?;
            l.Reset(&self.allocator)?;
            l.ResourceBarrier(&moves.iter().map(|m| transition(m.0, m.1, common, m.2)).collect::<Vec<_>>());
            l.EncodeFrame(&self.encoder, &self.heap, &input, &output);
            l.ResourceBarrier(&[transition(&self.raw_info, all, write, read)]);
            moves[1].2 = read;
            let from = D3D12_VIDEO_ENCODER_RESOLVE_METADATA_INPUT_ARGUMENTS { EncoderCodec: CODEC, EncoderProfile: self.d.profile(), EncoderInputFormat: DXGI_FORMAT_NV12, EncodedPictureEffectiveResolution: self.d.size, HWLayoutMetadata: at(&self.raw_info) };
            let to = D3D12_VIDEO_ENCODER_RESOLVE_METADATA_OUTPUT_ARGUMENTS { ResolvedLayoutMetadata: at(&self.info) };
            l.ResolveEncoderOutputMetadata(&from, &to);
            l.ResourceBarrier(&moves.iter().map(|m| transition(m.0, m.1, m.2, common)).collect::<Vec<_>>());
            l.Close()?;
            self.queue.ExecuteCommandLists(&[Some(l.cast()?)]);
            let v = self.fence.signal(&self.queue)?;
            if !self.fence.wait(v, 3000) {
                return Err(DXGI_ERROR_DEVICE_HUNG.into());
            }
            let mut p = std::ptr::null_mut();
            self.info.Map(0, None, Some(&mut p))?;
            let info = std::ptr::read_unaligned(p as *const D3D12_VIDEO_ENCODER_OUTPUT_METADATA);
            self.info.Unmap(0, Some(&D3D12_RANGE::default()));
            let size = info.EncodedBitstreamWrittenBytesCount;
            if info.EncodeErrorFlags != 0 || size == 0 || size > self.bits_size {
                super::note(&format!("imagem recusada pelo codificador: {:#x}, {size} bytes", info.EncodeErrorFlags));
                return Err(DXGI_ERROR_DRIVER_INTERNAL_ERROR.into());
            }
            let mut p = std::ptr::null_mut();
            self.bits.Map(0, Some(&D3D12_RANGE { Begin: 0, End: size as usize }), Some(&mut p))?;
            self.out.clear();
            with_lengths(std::slice::from_raw_parts(p as *const u8, size as usize), &mut self.out);
            self.bits.Unmap(0, Some(&D3D12_RANGE::default()));
        }
        self.side ^= 1;
        self.count += 1;
        each(slot, key, &self.out);
        Ok(())
    }
}
impl Drop for Direct {
    fn drop(&mut self) {
        self.fence.wait(self.fence.last, 2000);
    }
}

/// Start codes out, lengths in; headers and markers MP4 keeps elsewhere are left out. Returns the headers found.
pub fn with_lengths(b: &[u8], out: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut headers = vec![];
    for u in h264::units(b) {
        match u[0] & 31 {
            7 | 8 => headers.push(u.to_vec()),
            6 | 9 | 12 => {}
            _ => {
                out.extend((u.len() as u32).to_be_bytes());
                out.extend_from_slice(u);
            }
        }
    }
    headers
}

