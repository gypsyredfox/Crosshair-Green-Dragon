//! Turns the screen picture into the video picture (size and colours) on the graphics card's compute queue, which works
//! beside the game's drawing instead of interrupting it. About 0.05 ms of the card per picture at 3440x1440.

use super::screen::{Pointer, Screen};
use std::collections::VecDeque;
use std::mem::{size_of, ManuallyDrop};
use windows::core::{Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::*;

pub static SHADER: &[u8] = include_bytes!("nv12.cso");
const LISTS: usize = 8;
/// Largest pointer Windows hands over is 256x256; two copies, so one can change while the other is read.
pub const POINTER_TEXELS: usize = 256 * 256;

/// A fence with an event to sleep on.
pub struct Fence {
    pub fence: ID3D12Fence,
    event: HANDLE,
    pub last: u64,
}
unsafe impl Send for Fence {}
impl Fence {
    pub fn new(dev: &ID3D12Device) -> Result<Fence> {
        unsafe { Ok(Fence { fence: dev.CreateFence(0, D3D12_FENCE_FLAG_NONE)?, event: CreateEventW(None, false, false, None)?, last: 0 }) }
    }
    pub fn signal(&mut self, q: &ID3D12CommandQueue) -> Result<u64> {
        self.last += 1;
        unsafe { q.Signal(&self.fence, self.last)? };
        Ok(self.last)
    }
    /// Sleeps until `v` is reached; false when it takes longer than `ms`.
    pub fn wait(&self, v: u64, ms: u32) -> bool {
        unsafe {
            if self.fence.GetCompletedValue() >= v {
                return true;
            }
            let _ = ResetEvent(self.event);
            self.fence.SetEventOnCompletion(v, self.event).is_ok() && (WaitForSingleObject(self.event, ms) == WAIT_OBJECT_0 || self.fence.GetCompletedValue() >= v)
        }
    }
}
impl Drop for Fence {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.event) };
    }
}

/// Waits for the Direct3D 11 side to finish what it was given. On the processor, sleeping: letting one queue of the card
/// wait for the other cost the game about 3% (measured 27/12/2026).
pub struct Finished {
    fence: ID3D11Fence,
    event: HANDLE,
    last: u64,
}
impl Finished {
    pub fn new(device: &ID3D11Device5) -> Result<Finished> {
        let mut f: Option<ID3D11Fence> = None;
        unsafe {
            device.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f)?;
            Ok(Finished { fence: f.ok_or(E_FAIL)?, event: CreateEventW(None, false, false, None)?, last: 0 })
        }
    }
    pub fn settle(&mut self, context: &ID3D11DeviceContext4) -> Result<()> {
        unsafe {
            self.last += 1;
            context.Signal(&self.fence, self.last)?;
            context.Flush();
            if self.fence.GetCompletedValue() < self.last {
                self.fence.SetEventOnCompletion(self.last, self.event)?;
                if WaitForSingleObject(self.event, 1000) != WAIT_OBJECT_0 && self.fence.GetCompletedValue() < self.last {
                    return Err(DXGI_ERROR_DEVICE_HUNG.into());
                }
            }
            Ok(())
        }
    }
}
impl Drop for Finished {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.event) };
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Constants {
    uvx: [f32; 2],
    uvy: [f32; 2],
    origin: [f32; 2],
    size: [u32; 2],
    pmin: [i32; 2],
    pscale: [f32; 2],
    first: [u32; 2],
    psize: [u32; 2],
    tap: [f32; 2],
    mode: u32,
}

pub fn device(adapter: &IDXGIAdapter1) -> Result<ID3D12Device> {
    let mut d: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut d)? };
    d.ok_or_else(|| E_FAIL.into())
}

pub fn heap(t: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() }
}

/// Memory the processor reads and any queue of the card writes (the plain readback kind only takes copies).
pub fn readable(dev: &ID3D12Device) -> D3D12_HEAP_PROPERTIES {
    unsafe { dev.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_READBACK) }
}

pub fn buffer(dev: &ID3D12Device, kind: D3D12_HEAP_PROPERTIES, bytes: u64) -> Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_BUFFER, Width: bytes, Height: 1, DepthOrArraySize: 1, MipLevels: 1, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ..Default::default() };
    let state = if kind.Type == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
    unsafe { dev.CreateCommittedResource(&kind, D3D12_HEAP_FLAG_NONE, &d, state, None, &mut r)? };
    r.ok_or_else(|| E_FAIL.into())
}

pub fn texture(dev: &ID3D12Device, w: u32, h: u32, layers: u16, flags: D3D12_RESOURCE_FLAGS, shared: bool) -> Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    let d = D3D12_RESOURCE_DESC { Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: w as u64, Height: h, DepthOrArraySize: layers, MipLevels: 1, Format: DXGI_FORMAT_NV12, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Flags: flags, ..Default::default() };
    unsafe { dev.CreateCommittedResource(&heap(D3D12_HEAP_TYPE_DEFAULT), if shared { D3D12_HEAP_FLAG_SHARED } else { D3D12_HEAP_FLAG_NONE }, &d, D3D12_RESOURCE_STATE_COMMON, None, &mut r)? };
    r.ok_or_else(|| E_FAIL.into())
}

/// A resource named in a description without taking part in its count (the description does not outlive the call).
pub fn borrowed(r: &ID3D12Resource) -> ManuallyDrop<Option<ID3D12Resource>> {
    unsafe { std::mem::transmute_copy(r) }
}

pub fn transition(r: &ID3D12Resource, sub: u32, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE, Anonymous: D3D12_RESOURCE_BARRIER_0 { Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER { pResource: borrowed(r), Subresource: sub, StateBefore: from, StateAfter: to }) } }
}

pub struct Painter {
    dev: ID3D12Device,
    queue: ID3D12CommandQueue,
    signature: ID3D12RootSignature,
    program: ID3D12PipelineState,
    heap: ID3D12DescriptorHeap,
    step: usize,
    lists: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    n: usize,
    pub fence: Fence,
    /// Says when Windows finished writing the screen picture.
    ready: Finished,
    /// The screen's shared surfaces, opened on this side. The first element keeps the original alive.
    known: VecDeque<(ID3D11Texture2D, ID3D12Resource)>,
    pointer: ID3D12Resource,
    pointer_map: *mut [f32; 4],
    pointer_side: usize,
    pointer_version: u32,
    pub width: u32,
    pub height: u32,
}
unsafe impl Send for Painter {}

impl Painter {
    pub fn new(dev: &ID3D12Device, screen: &Screen, width: u32, height: u32) -> Result<Painter> {
        unsafe {
            let queue: ID3D12CommandQueue = dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COMPUTE, Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0, ..Default::default() })?;
            let range = |t, n, at| D3D12_DESCRIPTOR_RANGE { RangeType: t, NumDescriptors: n, OffsetInDescriptorsFromTableStart: at, ..Default::default() };
            let ranges = [range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, 2, 0), range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, 2, 2)];
            let params = [
                D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE, Anonymous: D3D12_ROOT_PARAMETER_0 { DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 2, pDescriptorRanges: ranges.as_ptr() } }, ..Default::default() },
                D3D12_ROOT_PARAMETER { ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS, Anonymous: D3D12_ROOT_PARAMETER_0 { Constants: D3D12_ROOT_CONSTANTS { Num32BitValues: size_of::<Constants>() as u32 / 4, ..Default::default() } }, ..Default::default() },
            ];
            let clamp = D3D12_TEXTURE_ADDRESS_MODE_CLAMP;
            let sampler = D3D12_STATIC_SAMPLER_DESC { Filter: D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT, AddressU: clamp, AddressV: clamp, AddressW: clamp, MaxLOD: 1.0, ..Default::default() };
            let mut blob = None;
            D3D12SerializeRootSignature(&D3D12_ROOT_SIGNATURE_DESC { NumParameters: 2, pParameters: params.as_ptr(), NumStaticSamplers: 1, pStaticSamplers: &sampler, ..Default::default() }, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
            let blob = blob.ok_or(windows::core::Error::from(E_FAIL))?;
            let signature: ID3D12RootSignature = dev.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()))?;
            let program = dev.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC { pRootSignature: std::mem::transmute_copy(&signature), CS: D3D12_SHADER_BYTECODE { pShaderBytecode: SHADER.as_ptr() as _, BytecodeLength: SHADER.len() }, ..Default::default() })?;
            let heap_: ID3D12DescriptorHeap = dev.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 4 * LISTS as u32, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 })?;
            let mut lists = vec![];
            for _ in 0..LISTS {
                let a: ID3D12CommandAllocator = dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)?;
                let l: ID3D12GraphicsCommandList = dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COMPUTE, &a, &program)?;
                l.Close()?;
                lists.push((a, l));
            }
            let pointer = buffer(dev, heap(D3D12_HEAP_TYPE_UPLOAD), (POINTER_TEXELS * 2 * 16) as u64)?;
            let mut map = std::ptr::null_mut();
            pointer.Map(0, None, Some(&mut map))?;
            Ok(Painter {
                queue,
                signature,
                program,
                step: dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize,
                heap: heap_,
                lists,
                n: 0,
                fence: Fence::new(dev)?,
                ready: Finished::new(screen.device())?,
                known: VecDeque::new(),
                pointer,
                pointer_map: map as _,
                pointer_side: 0,
                pointer_version: 0,
                width,
                height,
                dev: dev.clone(),
            })
        }
    }

    fn open(&mut self, t: &ID3D11Texture2D) -> Result<ID3D12Resource> {
        if let Some(k) = self.known.iter().find(|k| k.0 == *t) {
            return Ok(k.1.clone());
        }
        unsafe {
            let h = t.cast::<IDXGIResource1>()?.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, None)?;
            let mut r: Option<ID3D12Resource> = None;
            let e = self.dev.OpenSharedHandle(h, &mut r);
            let _ = CloseHandle(h);
            e?;
            let r = r.ok_or(windows::core::Error::from(E_FAIL))?;
            self.known.push_back((t.clone(), r.clone()));
            if self.known.len() > 4 {
                self.known.pop_front();
            }
            Ok(r)
        }
    }

    /// An error when the card itself went away (driver restarted), not only the screen.
    pub fn removed(&self) -> Result<()> {
        unsafe { self.dev.GetDeviceRemovedReason() }
    }

    /// Lets go of surfaces of a screen that was closed.
    pub fn forget(&mut self) {
        self.fence.wait(self.fence.last, 1000);
        self.known.clear();
    }

    /// Paints `from` into `to` (NV12). Returns the fence value that marks it done; `from` must stay held until then.
    pub fn paint(&mut self, screen: &Screen, from: &ID3D11Texture2D, to: &ID3D12Resource) -> Result<u64> {
        self.ready.settle(screen.context())?;
        let src = self.open(from)?;
        let mut c = layout(screen.width, screen.height, screen.rotation, self.width, self.height);
        let p = &screen.pointer;
        if p.visible && p.version != self.pointer_version {
            self.pointer_version = p.version;
            self.pointer_side ^= 1;
            let n = p.texels.len().min(POINTER_TEXELS);
            unsafe { std::ptr::copy_nonoverlapping(p.texels.as_ptr(), self.pointer_map.add(self.pointer_side * POINTER_TEXELS), n) };
        }
        unsafe {
            let i = self.n % LISTS;
            self.n += 1;
            // The allocator of this list was last used LISTS pictures ago.
            if self.fence.last >= LISTS as u64 && !self.fence.wait(self.fence.last + 1 - LISTS as u64, 1000) {
                return Err(DXGI_ERROR_DEVICE_HUNG.into());
            }
            let cpu = |k: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetCPUDescriptorHandleForHeapStart().ptr + (i * 4 + k) * self.step };
            self.dev.CreateShaderResourceView(&src, None, cpu(0));
            self.dev.CreateShaderResourceView(&self.pointer, Some(&D3D12_SHADER_RESOURCE_VIEW_DESC { Format: DXGI_FORMAT_UNKNOWN, ViewDimension: D3D12_SRV_DIMENSION_BUFFER, Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Buffer: D3D12_BUFFER_SRV { FirstElement: (self.pointer_side * POINTER_TEXELS) as u64, NumElements: POINTER_TEXELS as u32, StructureByteStride: 16, Flags: D3D12_BUFFER_SRV_FLAG_NONE } } }), cpu(1));
            for (k, f) in [(0u32, DXGI_FORMAT_R8_UNORM), (1, DXGI_FORMAT_R8G8_UNORM)] {
                self.dev.CreateUnorderedAccessView(to, None, Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: f, ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D, Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: k } } }), cpu(2 + k as usize));
            }
            let (a, l) = &self.lists[i];
            a.Reset()?;
            l.Reset(a, &self.program)?;
            l.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            l.SetComputeRootSignature(&self.signature);
            l.SetComputeRootDescriptorTable(0, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.heap.GetGPUDescriptorHandleForHeapStart().ptr + (i * 4 * self.step) as u64 });
            let set = |c: &Constants| l.SetComputeRoot32BitConstants(1, size_of::<Constants>() as u32 / 4, c as *const _ as _, 0);
            let all = D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES;
            l.ResourceBarrier(&[transition(to, all, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            set(&c);
            l.Dispatch(self.width.div_ceil(16), self.height.div_ceil(16), 1);
            if let Some((first, count)) = place_pointer(&mut c, p, screen.width, screen.height) {
                // Same pixels again, this time with the pointer: only after the first pass.
                l.ResourceBarrier(&[D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE, Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: borrowed(to) }) } }]);
                c.first = first;
                set(&c);
                l.Dispatch(count[0], count[1], 1);
            }
            l.ResourceBarrier(&[transition(to, all, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)]);
            l.Close()?;
            self.queue.ExecuteCommandLists(&[Some(l.cast()?)]);
            self.fence.signal(&self.queue)
        }
    }
}
impl Drop for Painter {
    fn drop(&mut self) {
        self.fence.wait(self.fence.last, 2000);
    }
}

/// The part of the video the screen fills (whole, unless the screen changed shape in the middle of a recording).
fn fit(sw: u32, sh: u32, w: u32, h: u32) -> (f32, f32, f32, f32) {
    let k = (w as f32 / sw as f32).min(h as f32 / sh as f32);
    let (vw, vh) = (sw as f32 * k, sh as f32 * k);
    // A size rounded to even numbers is not a border.
    let (vw, vh) = (if (w as f32 - vw).abs() < 2.5 { w as f32 } else { vw }, if (h as f32 - vh).abs() < 2.5 { h as f32 } else { vh });
    ((w as f32 - vw) / 2.0, (h as f32 - vh) / 2.0, vw, vh)
}

fn layout(sw: u32, sh: u32, rotation: DXGI_MODE_ROTATION, w: u32, h: u32) -> Constants {
    let (ox, oy, vw, vh) = fit(sw, sh, w, h);
    // X and Y go 0 to 1 over the picture; a turned screen is stored lying down.
    let (dx, dy) = (1.0 / vw, 1.0 / vh);
    let (x0, y0) = (-ox * dx, -oy * dy);
    let (uvx, uvy, origin) = match rotation {
        DXGI_MODE_ROTATION_ROTATE90 => ([0.0, -dx], [dy, 0.0], [y0, 1.0 - x0]),
        DXGI_MODE_ROTATION_ROTATE180 => ([-dx, 0.0], [0.0, -dy], [1.0 - x0, 1.0 - y0]),
        DXGI_MODE_ROTATION_ROTATE270 => ([0.0, dx], [-dy, 0.0], [1.0 - y0, x0]),
        _ => ([dx, 0.0], [0.0, dy], [x0, y0]),
    };
    let same = (sw, sh) == (w, h) && (rotation == DXGI_MODE_ROTATION_IDENTITY || rotation == DXGI_MODE_ROTATION_UNSPECIFIED);
    Constants { uvx, uvy, origin, size: [w, h], tap: [0.25; 2], mode: same as u32, ..Default::default() }
}

/// The values for the shader as plain words: for the whole picture and, with a pointer to draw, for the second pass and
/// the blocks it covers.
#[allow(clippy::type_complexity)]
pub fn constants(s: &Screen, w: u32, h: u32) -> (Vec<u32>, Option<(Vec<u32>, [u32; 2])>) {
    let words = |c: &Constants| unsafe { std::slice::from_raw_parts(c as *const _ as *const u32, size_of::<Constants>() / 4) }.to_vec();
    let mut c = layout(s.width, s.height, s.rotation, w, h);
    let plain = words(&c);
    let over = place_pointer(&mut c, &s.pointer, s.width, s.height).map(|(first, count)| {
        c.first = first;
        (words(&c), count)
    });
    (plain, over)
}

/// A picture of the video, on the side of the card's interfaces its encoder works with.
#[derive(Clone)]
pub enum Picture {
    Twelve(ID3D12Resource),
    Eleven(ID3D11Texture2D),
}
unsafe impl Send for Picture {}

pub enum Brush {
    Twelve(Painter),
    Eleven(super::paint11::Painter11),
}

impl Brush {
    pub fn paint(&mut self, s: &Screen, from: &ID3D11Texture2D, to: &Picture) -> Result<u64> {
        match (self, to) {
            (Brush::Twelve(p), Picture::Twelve(t)) => p.paint(s, from, t),
            (Brush::Eleven(p), Picture::Eleven(t)) => p.paint(s, from, t).map(|_| 0),
            _ => Err(E_FAIL.into()),
        }
    }
    /// Value of the last picture painted, and whether it is finished.
    pub fn last(&self) -> u64 {
        if let Brush::Twelve(p) = self { p.fence.last } else { 0 }
    }
    pub fn finished(&self) -> bool {
        if let Brush::Twelve(p) = self { p.fence.wait(p.fence.last, 2000) } else { true }
    }
    pub fn forget(&mut self) {
        match self {
            Brush::Twelve(p) => p.forget(),
            Brush::Eleven(p) => p.forget(),
        }
    }
    pub fn removed(&self) -> Result<()> {
        match self {
            Brush::Twelve(p) => p.removed(),
            Brush::Eleven(p) => p.removed(),
        }
    }
}

/// Fills in the pointer and returns the blocks it touches: first one and how many groups to run.
fn place_pointer(c: &mut Constants, p: &Pointer, sw: u32, sh: u32) -> Option<([u32; 2], [u32; 2])> {
    if !p.visible || p.w == 0 || p.h == 0 {
        return None;
    }
    let (ox, oy, vw, vh) = fit(sw, sh, c.size[0], c.size[1]);
    let (kx, ky) = (vw / sw as f32, vh / sh as f32);
    let (x0, y0) = ((ox + p.x as f32 * kx).round() as i32, (oy + p.y as f32 * ky).round() as i32);
    let (x1, y1) = (x0 + (p.w as f32 * kx).ceil() as i32 + 1, y0 + (p.h as f32 * ky).ceil() as i32 + 1);
    let (w, h) = (c.size[0] as i32, c.size[1] as i32);
    if x1 <= 0 || y1 <= 0 || x0 >= w || y0 >= h {
        return None;
    }
    c.pmin = [x0, y0];
    c.pscale = [1.0 / kx, 1.0 / ky];
    c.psize = [p.w, p.h];
    c.mode |= 2;
    let first = [x0.max(0) as u32 / 16, y0.max(0) as u32 / 16];
    let end = [(x1.min(w) as u32).div_ceil(16), (y1.min(h) as u32).div_ceil(16)];
    Some((first, [end[0] - first[0], end[1] - first[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_size_is_copied_pixel_by_pixel() {
        assert_eq!(layout(3440, 1440, DXGI_MODE_ROTATION_IDENTITY, 3440, 1440).mode, 1);
        assert_eq!(layout(3440, 1440, DXGI_MODE_ROTATION_IDENTITY, 2580, 1080).mode, 0);
    }

    #[test]
    fn turned_screens_map_to_the_right_corner() {
        let at = |c: &Constants, x: f32, y: f32| [c.origin[0] + x * c.uvx[0] + y * c.uvy[0], c.origin[1] + x * c.uvx[1] + y * c.uvy[1]];
        let near = |a: [f32; 2], b: [f32; 2]| assert!((a[0] - b[0]).abs() < 1e-4 && (a[1] - b[1]).abs() < 1e-4, "{a:?} {b:?}");
        let c = layout(1080, 1920, DXGI_MODE_ROTATION_ROTATE90, 1080, 1920);
        near(at(&c, 0.0, 0.0), [0.0, 1.0]);
        near(at(&c, 1080.0, 0.0), [0.0, 0.0]);
        near(at(&c, 0.0, 1920.0), [1.0, 1.0]);
        let c = layout(1920, 1080, DXGI_MODE_ROTATION_ROTATE180, 1920, 1080);
        near(at(&c, 0.0, 0.0), [1.0, 1.0]);
    }

    #[test]
    fn a_screen_that_changed_shape_gets_borders() {
        let (x, y, w, h) = fit(1920, 1080, 2580, 1080);
        assert!((x - 330.0).abs() < 1.0 && y == 0.0 && (w - 1920.0).abs() < 1.0 && h == 1080.0);
    }

    #[test]
    fn pointer_covers_only_its_blocks() {
        let mut c = layout(1920, 1080, DXGI_MODE_ROTATION_IDENTITY, 1920, 1080);
        let mut p = Pointer { visible: true, x: 100, y: -5, w: 32, h: 32, ..Default::default() };
        assert_eq!(place_pointer(&mut c, &p, 1920, 1080), Some(([6, 0], [3, 2])));
        p.x = 1920;
        assert_eq!(place_pointer(&mut c, &p, 1920, 1080), None);
        p.visible = false;
        assert_eq!(place_pointer(&mut c, &p, 1920, 1080), None);
    }
}
