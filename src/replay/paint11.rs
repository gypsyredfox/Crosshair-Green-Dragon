//! The same painting as `paint`, all inside Direct3D 11 and on the device the driver's encoder uses. On AMD and Intel
//! nothing crosses from one interface of the card to another: a recording on a Radeon came out black that way.

use super::paint::{constants, Finished, POINTER_TEXELS, SHADER};
use super::screen::Screen;
use std::mem::size_of;
use windows::core::{Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

/// Side of the piece of the picture that is checked, in pixels.
const PIECE: u32 = 64;

pub struct Painter11 {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext4,
    lock: ID3D11Multithread,
    done: Finished,
    program: ID3D11ComputeShader,
    values: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    pointer: ID3D11Buffer,
    pointer_view: ID3D11ShaderResourceView,
    pointer_version: u32,
    /// Our copy of the screen: Windows' own surface is given back untouched.
    copy: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    views: Vec<(ID3D11Texture2D, [Option<ID3D11UnorderedAccessView>; 2])>,
    width: u32,
    height: u32,
    painted: u32,
    checked: bool,
}
unsafe impl Send for Painter11 {}

fn made<T>(v: Option<T>) -> Result<T> {
    v.ok_or_else(|| E_FAIL.into())
}

impl Painter11 {
    pub fn new(screen: &Screen, width: u32, height: u32) -> Result<Painter11> {
        unsafe {
            let dev: ID3D11Device = screen.device().cast()?;
            let lock: ID3D11Multithread = dev.cast()?;
            let _ = lock.SetMultithreadProtected(true);
            let mut program = None;
            dev.CreateComputeShader(SHADER, None, Some(&mut program))?;
            let bytes = constants(screen, width, height).0.len() * 4;
            let mut values = None;
            dev.CreateBuffer(&D3D11_BUFFER_DESC { ByteWidth: bytes.next_multiple_of(16) as u32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() }, None, Some(&mut values))?;
            let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
            let mut sampler = None;
            dev.CreateSamplerState(&D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, AddressU: clamp, AddressV: clamp, AddressW: clamp, MaxLOD: 1.0, ..Default::default() }, Some(&mut sampler))?;
            let mut pointer = None;
            let texel = size_of::<[f32; 4]>() as u32;
            dev.CreateBuffer(&D3D11_BUFFER_DESC { ByteWidth: POINTER_TEXELS as u32 * texel, Usage: D3D11_USAGE_DYNAMIC, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32, MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32, StructureByteStride: texel }, None, Some(&mut pointer))?;
            let pointer: ID3D11Buffer = made(pointer)?;
            let mut pointer_view = None;
            dev.CreateShaderResourceView(&pointer, None, Some(&mut pointer_view))?;
            Ok(Painter11 {
                ctx: screen.context().clone(),
                lock,
                done: Finished::new(screen.device())?,
                program: made(program)?,
                values: made(values)?,
                sampler: made(sampler)?,
                pointer,
                pointer_view: made(pointer_view)?,
                pointer_version: 0,
                copy: None,
                views: vec![],
                width,
                height,
                painted: 0,
                checked: false,
                dev,
            })
        }
    }

    pub fn forget(&mut self) {
        self.copy = None;
    }
    pub fn removed(&self) -> Result<()> {
        unsafe { self.dev.GetDeviceRemovedReason() }
    }

    /// Paints `from` into `to` (NV12) and waits, sleeping, for the card to finish.
    pub fn paint(&mut self, screen: &Screen, from: &ID3D11Texture2D, to: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            from.GetDesc(&mut d);
            let same = self.copy.as_ref().is_some_and(|(t, _)| {
                let mut o = D3D11_TEXTURE2D_DESC::default();
                t.GetDesc(&mut o);
                (o.Width, o.Height, o.Format) == (d.Width, d.Height, d.Format)
            });
            if !same {
                let desc = D3D11_TEXTURE2D_DESC { MipLevels: 1, ArraySize: 1, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, CPUAccessFlags: 0, MiscFlags: 0, ..d };
                let (mut t, mut v) = (None, None);
                self.dev.CreateTexture2D(&desc, None, Some(&mut t))?;
                let t: ID3D11Texture2D = made(t)?;
                self.dev.CreateShaderResourceView(&t, None, Some(&mut v))?;
                self.copy = Some((t, made(v)?));
            }
            if !self.views.iter().any(|v| v.0 == *to) {
                // The format chooses the plane: brightness, then colour.
                let view = |f| -> Result<Option<ID3D11UnorderedAccessView>> {
                    let mut v = None;
                    let d = D3D11_UNORDERED_ACCESS_VIEW_DESC { Format: f, ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D, Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 } } };
                    self.dev.CreateUnorderedAccessView(to, Some(&d), Some(&mut v))?;
                    Ok(v)
                };
                self.views.push((to.clone(), [view(DXGI_FORMAT_R8_UNORM)?, view(DXGI_FORMAT_R8G8_UNORM)?]));
            }
            let views = &self.views.iter().find(|v| v.0 == *to).ok_or(E_FAIL)?.1;
            let (copy, copy_view) = self.copy.as_ref().ok_or(E_FAIL)?;
            let p = &screen.pointer;
            let c = &self.ctx;
            // The encoder's thread uses the same context: nobody comes in between.
            self.lock.Enter();
            let r = (|| -> Result<()> {
                if p.visible && p.version != self.pointer_version {
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    c.Map(&self.pointer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
                    std::ptr::copy_nonoverlapping(p.texels.as_ptr(), m.pData as *mut [f32; 4], p.texels.len().min(POINTER_TEXELS));
                    c.Unmap(&self.pointer, 0);
                    self.pointer_version = p.version;
                }
                c.CopyResource(copy, from);
                let (plain, over) = constants(screen, self.width, self.height);
                let set = |v: &[u32]| {
                    let mut v = v.to_vec();
                    v.resize(v.len().next_multiple_of(4), 0);
                    c.UpdateSubresource(&self.values, 0, None, v.as_ptr() as _, 0, 0);
                };
                c.CSSetShader(&self.program, None);
                c.CSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                c.CSSetConstantBuffers(0, Some(&[Some(self.values.clone())]));
                c.CSSetShaderResources(0, Some(&[Some(copy_view.clone()), Some(self.pointer_view.clone())]));
                c.CSSetUnorderedAccessViews(0, 2, Some(views.as_ptr()), None);
                set(&plain);
                c.Dispatch(self.width.div_ceil(16), self.height.div_ceil(16), 1);
                if let Some((v, count)) = over {
                    set(&v);
                    c.Dispatch(count[0], count[1], 1);
                }
                c.CSSetUnorderedAccessViews(0, 2, Some([None, None].as_ptr()), None);
                c.CSSetShaderResources(0, Some(&[None, None]));
                Ok(())
            })();
            self.lock.Leave();
            r?;
            self.done.settle(c)?;
            self.painted += 1;
            if !self.checked && self.painted % 30 == 0 {
                self.check(to)?;
            }
            Ok(())
        }
    }

    /// Compares a piece of the screen with the same piece of the video, once: a card that paints nothing is found out
    /// here, instead of by who opens the recording.
    fn check(&mut self, to: &ID3D11Texture2D) -> Result<()> {
        let Some((copy, _)) = &self.copy else { return Ok(()) };
        let screen = self.brightness(copy)?;
        if screen < 40.0 {
            return Ok(()); // too dark to tell: try again later
        }
        let video = self.brightness(to)?;
        self.checked = true;
        let card = unsafe { self.dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
        let name = String::from_utf16_lossy(&card.Description).trim_end_matches('\0').to_string();
        super::note(&format!("imagem conferida em {name}: tela {screen:.0}, vídeo {video:.0}"));
        // 16 is black in a video, and 0 is a picture nobody painted.
        if video <= 18.0 { Err(DXGI_ERROR_DRIVER_INTERNAL_ERROR.into()) } else { Ok(()) }
    }

    /// Mean of the middle of a picture (0 to 255); in a video picture, of its brightness plane.
    fn brightness(&self, t: &ID3D11Texture2D) -> Result<f32> {
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            t.GetDesc(&mut d);
            let (x, y) = ((d.Width.saturating_sub(PIECE) / 2) & !1, (d.Height.saturating_sub(PIECE) / 2) & !1);
            let width = if d.Format == DXGI_FORMAT_NV12 { PIECE } else { PIECE * 4 } as usize;
            let desc = D3D11_TEXTURE2D_DESC { Width: PIECE, Height: PIECE, MipLevels: 1, ArraySize: 1, Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..d };
            let mut s = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut s))?;
            let s: ID3D11Texture2D = made(s)?;
            self.ctx.CopySubresourceRegion(&s, 0, 0, 0, 0, t, 0, Some(&D3D11_BOX { left: x, top: y, front: 0, right: x + PIECE, bottom: y + PIECE, back: 1 }));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let mut sum = 0u64;
            for row in 0..PIECE as usize {
                let line = std::slice::from_raw_parts((m.pData as *const u8).add(row * m.RowPitch as usize), width);
                sum += line.iter().enumerate().filter(|(i, _)| width == PIECE as usize || i % 4 != 3).map(|(_, v)| *v as u64).sum::<u64>();
            }
            self.ctx.Unmap(&s, 0);
            Ok(sum as f32 / (PIECE * PIECE * if width == PIECE as usize { 1 } else { 3 }) as f32)
        }
    }
}
