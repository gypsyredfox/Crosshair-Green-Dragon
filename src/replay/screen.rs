//! What is on the screen, through Desktop Duplication. Measured side by side with the game holding the graphics card at
//! 100% (27/12/2026): this way every picture arrived, with no gap; Windows.Graphics.Capture lost 3 to 13% of them.
//!
//! The picture stays held until the next one is wanted: while it is held Windows does not copy the changes in between,
//! which is what makes this cheap for the game.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::StationsAndDesktops::*;

/// The mouse pointer as the screen shows it. `alpha` above 1 in a texel means "invert what is behind".
#[derive(Clone, Default)]
pub struct Pointer {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub texels: Vec<[f32; 4]>,
    /// Changes with the picture of the pointer.
    pub version: u32,
}

pub struct Frame {
    pub texture: ID3D11Texture2D,
}

pub enum Next {
    Frame(Frame),
    /// Nothing changed on the screen.
    Same,
    /// The screen went away for a moment (another resolution, a password prompt): open it again.
    Lost,
}

pub struct Screen {
    device: ID3D11Device5,
    context: ID3D11DeviceContext4,
    output: IDXGIOutput5,
    dup: Option<IDXGIOutputDuplication>,
    held: bool,
    primed: bool,
    pub width: u32,
    pub height: u32,
    pub rotation: DXGI_MODE_ROTATION,
    pub pointer: Pointer,
}

/// The main screen and the graphics card it is plugged into.
pub fn main_output() -> Result<(IDXGIAdapter1, IDXGIOutput, DXGI_OUTPUT_DESC)> {
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut a = 0;
        while let Ok(adapter) = f.EnumAdapters1(a) {
            a += 1;
            let mut o = 0;
            while let Ok(out) = adapter.EnumOutputs(o) {
                o += 1;
                let d = out.GetDesc()?;
                if d.AttachedToDesktop.as_bool() && d.DesktopCoordinates.left == 0 && d.DesktopCoordinates.top == 0 {
                    return Ok((adapter, out, d));
                }
            }
        }
        Err(DXGI_ERROR_NOT_FOUND.into())
    }
}

/// Windows only hands the screen to a thread that belongs to the desktop being shown, and that one changes (lock screen,
/// administrator prompt).
fn use_visible_desktop() {
    unsafe {
        if let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0)) {
            // In use by this thread from here on; closing it is refused, and harmless, while that is so.
            let _ = SetThreadDesktop(d);
            let _ = CloseDesktop(d);
        }
    }
}

impl Screen {
    pub fn open(adapter: &IDXGIAdapter1, output: &IDXGIOutput) -> Result<Screen> {
        unsafe {
            let (mut d, mut c) = (None, None);
            D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c))?;
            let r = output.GetDesc()?.DesktopCoordinates;
            let mut s = Screen {
                device: d.unwrap().cast()?,
                context: c.unwrap().cast()?,
                output: output.cast()?,
                dup: None,
                held: false,
                primed: false,
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
                rotation: DXGI_MODE_ROTATION_IDENTITY,
                pointer: Pointer::default(),
            };
            s.reopen()?;
            Ok(s)
        }
    }

    pub fn device(&self) -> &ID3D11Device5 {
        &self.device
    }
    pub fn context(&self) -> &ID3D11DeviceContext4 {
        &self.context
    }

    /// Starts (again) receiving the screen. Fails while Windows shows a protected screen; try later.
    pub fn reopen(&mut self) -> Result<()> {
        unsafe {
            self.release();
            self.dup = None;
            self.primed = false;
            use_visible_desktop();
            // Always 8 bits: Windows converts an HDR desktop by itself.
            let dup = self.output.DuplicateOutput1(&self.device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])?;
            let d = dup.GetDesc();
            (self.width, self.height, self.rotation) = (d.ModeDesc.Width, d.ModeDesc.Height, d.Rotation);
            self.dup = Some(dup);
            Ok(())
        }
    }

    fn release(&mut self) {
        if std::mem::take(&mut self.held) {
            if let Some(d) = &self.dup {
                let _ = unsafe { d.ReleaseFrame() };
            }
        }
    }

    /// The newest picture, waiting up to `ms` for one. It stays valid until the next call.
    pub fn next(&mut self, ms: u32) -> Next {
        self.release();
        let Some(dup) = self.dup.clone() else { return Next::Lost };
        unsafe {
            let (mut info, mut res) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
            match dup.AcquireNextFrame(ms, &mut info, &mut res) {
                Ok(()) => self.held = true,
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Next::Same,
                Err(_) => {
                    self.dup = None;
                    return Next::Lost;
                }
            }
            let was = (self.pointer.visible, self.pointer.x, self.pointer.y, self.pointer.version);
            if info.LastMouseUpdateTime != 0 {
                self.pointer.visible = info.PointerPosition.Visible.as_bool();
                (self.pointer.x, self.pointer.y) = (info.PointerPosition.Position.x, info.PointerPosition.Position.y);
            }
            if info.PointerShapeBufferSize > 0 {
                self.read_shape(&dup, info.PointerShapeBufferSize);
            }
            let pointer_moved = was != (self.pointer.visible, self.pointer.x, self.pointer.y, self.pointer.version) && (was.0 || self.pointer.visible);
            self.primed |= info.LastPresentTime != 0;
            // Before the first real picture the surface is still empty.
            if !self.primed || (info.LastPresentTime == 0 && !pointer_moved) {
                return Next::Same;
            }
            match res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                Some(texture) => Next::Frame(Frame { texture }),
                None => Next::Same,
            }
        }
    }

    fn read_shape(&mut self, dup: &IDXGIOutputDuplication, size: u32) {
        let mut buf = vec![0u8; size as usize];
        let (mut need, mut info) = (0, DXGI_OUTDUPL_POINTER_SHAPE_INFO::default());
        if unsafe { dup.GetFramePointerShape(size, buf.as_mut_ptr() as _, &mut need, &mut info) }.is_err() {
            return;
        }
        if let Some((w, h, texels)) = shape(&info, &buf) {
            let p = &mut self.pointer;
            (p.w, p.h, p.texels) = (w, h, texels);
            p.version = p.version.wrapping_add(1);
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.release();
    }
}

/// The three ways Windows describes a pointer, as one picture.
fn shape(i: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, b: &[u8]) -> Option<(u32, u32, Vec<[f32; 4]>)> {
    const INVERT: [f32; 4] = [0.0, 0.0, 0.0, 2.0];
    const CLEAR: [f32; 4] = [0.0; 4];
    let (w, pitch) = (i.Width as usize, i.Pitch as usize);
    let mono = i.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let h = if mono { i.Height as usize / 2 } else { i.Height as usize };
    if w == 0 || h == 0 || w > 256 || h > 256 || b.len() < pitch * i.Height as usize || pitch < if mono { w.div_ceil(8) } else { w * 4 } {
        return None;
    }
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            out.push(if mono {
                let bit = |row: usize| b[row * pitch + x / 8] >> (7 - x % 8) & 1 == 1;
                match (bit(y), bit(y + h)) {
                    (false, false) => [0.0, 0.0, 0.0, 1.0],
                    (false, true) => [1.0; 4],
                    (true, false) => CLEAR,
                    (true, true) => INVERT,
                }
            } else {
                let p = &b[y * pitch + x * 4..][..4];
                let c = [p[2] as f32 / 255.0, p[1] as f32 / 255.0, p[0] as f32 / 255.0];
                if i.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                    match (p[3], c == [0.0; 3]) {
                        (0, _) => [c[0], c[1], c[2], 1.0],
                        (_, true) => CLEAR,
                        _ => INVERT,
                    }
                } else {
                    [c[0], c[1], c[2], p[3] as f32 / 255.0]
                }
            });
        }
    }
    Some((w as u32, h as u32, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_shapes() {
        let i = DXGI_OUTDUPL_POINTER_SHAPE_INFO { Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32, Width: 8, Height: 2, Pitch: 1, ..Default::default() };
        let (w, h, t) = shape(&i, &[0b0011_0000, 0b0101_0000]).unwrap();
        assert_eq!((w, h), (8, 1));
        assert_eq!(t[..4], [[0.0, 0.0, 0.0, 1.0], [1.0; 4], [0.0; 4], [0.0, 0.0, 0.0, 2.0]]);
        let i = DXGI_OUTDUPL_POINTER_SHAPE_INFO { Type: DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32, Width: 1, Height: 1, Pitch: 4, ..Default::default() };
        assert_eq!(shape(&i, &[255, 0, 0, 255]).unwrap().2[0], [0.0, 0.0, 1.0, 1.0]);
        assert!(shape(&i, &[0, 0]).is_none());
    }
}
