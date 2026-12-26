//! Global input without hooks or injection: Raw Input for keyboard, mouse and HID pads, XInput polling for Xbox pads.
use windows::Win32::Foundation::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::XboxController::*;
use windows::Win32::UI::Input::*;

#[derive(Debug, PartialEq, Clone)]
pub enum Event {
    Button { vk: u32, down: bool },
    Pad { name: &'static str, down: bool },
}

/// Mouse buttons, as virtual keys.
pub fn is_mouse(vk: u32) -> bool {
    matches!(vk, 1 | 2 | 4 | 5 | 6)
}

/// Listens to the mouse, or stops. Windows wakes the program for every movement, a thousand times a second or more, so
/// only while some shortcut or animation needs a button.
pub fn listen_mouse(hwnd: HWND, on: bool) {
    let d = if on {
        RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd }
    } else {
        RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() }
    };
    unsafe {
        let _ = RegisterRawInputDevices(&[d], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }
}

pub fn register(hwnd: HWND, with_hid_pads: bool) {
    let mut list = vec![
        RAWINPUTDEVICE { usUsagePage: 1, usUsage: 6, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd },
    ];
    if with_hid_pads {
        list.push(RAWINPUTDEVICE { usUsagePage: 1, usUsage: 5, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd });
    } else {
        list.push(RAWINPUTDEVICE { usUsagePage: 1, usUsage: 5, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() });
    }
    unsafe {
        let _ = RegisterRawInputDevices(&list, std::mem::size_of::<RAWINPUTDEVICE>() as u32);
    }
}

/// Button transitions in one RAWMOUSE report, as (flag, vk, down).
const MOUSE_FLAGS: [(u16, u32, bool); 10] = [
    (0x0001, 1, true),
    (0x0002, 1, false),
    (0x0004, 2, true),
    (0x0008, 2, false),
    (0x0010, 4, true),
    (0x0020, 4, false),
    (0x0040, 5, true),
    (0x0080, 5, false),
    (0x0100, 6, true),
    (0x0200, 6, false),
];

pub fn mouse_events(flags: u16) -> Vec<Event> {
    MOUSE_FLAGS.iter().filter(|(f, _, _)| flags & f != 0).map(|(_, vk, down)| Event::Button { vk: *vk, down: *down }).collect()
}

#[derive(Default)]
pub struct Reader {
    buf: Vec<u64>,
    pads: PadStates,
}

impl Reader {
    /// Decodes one WM_INPUT message.
    pub fn read(&mut self, lparam: LPARAM) -> Vec<Event> {
        unsafe {
            let handle = HRAWINPUT(lparam.0 as *mut _);
            let header = std::mem::size_of::<RAWINPUTHEADER>() as u32;
            let mut size = 0u32;
            if GetRawInputData(handle, RID_INPUT, None, &mut size, header) != 0 || size == 0 {
                return vec![];
            }
            self.buf.resize((size as usize).div_ceil(8), 0);
            if GetRawInputData(handle, RID_INPUT, Some(self.buf.as_mut_ptr() as *mut _), &mut size, header) != size {
                return vec![];
            }
            let raw = &*(self.buf.as_ptr() as *const RAWINPUT);
            match RID_DEVICE_INFO_TYPE(raw.header.dwType) {
                RIM_TYPEMOUSE => mouse_events(raw.data.mouse.Anonymous.Anonymous.usButtonFlags),
                RIM_TYPEKEYBOARD => {
                    let k = raw.data.keyboard;
                    vec![Event::Button { vk: k.VKey as u32, down: k.Flags & 1 == 0 }]
                }
                RIM_TYPEHID => {
                    let hid = &raw.data.hid;
                    let bytes = std::slice::from_raw_parts(hid.bRawData.as_ptr(), (hid.dwSizeHid * hid.dwCount) as usize);
                    match sony_kind(raw.header.hDevice) {
                        Some(kind) => self.pads.update(parse_sony(kind, bytes)),
                        None => vec![],
                    }
                }
                _ => vec![],
            }
        }
    }

    pub fn poll_xinput(&mut self) -> Vec<Event> {
        self.pads.poll()
    }

    /// Whether any XInput controller answered on the last poll.
    pub fn pad_connected(&self) -> bool {
        self.pads.connected.iter().any(|c| *c)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sony {
    Ds4,
    Ds5,
}

fn sony_kind(device: HANDLE) -> Option<Sony> {
    unsafe {
        let mut info = RID_DEVICE_INFO { cbSize: std::mem::size_of::<RID_DEVICE_INFO>() as u32, ..Default::default() };
        let mut size = info.cbSize;
        let n = GetRawInputDeviceInfoW(Some(device), RIDI_DEVICEINFO, Some(&mut info as *mut _ as *mut _), &mut size);
        if n == u32::MAX || info.dwType != RIM_TYPEHID {
            return None;
        }
        let h = info.Anonymous.hid;
        match (h.dwVendorId, h.dwProductId) {
            (0x054C, 0x05C4 | 0x09CC) => Some(Sony::Ds4),
            (0x054C, 0x0CE6) => Some(Sony::Ds5),
            _ => None,
        }
    }
}

const NAMES: [&str; 16] = ["A", "B", "X", "Y", "LB", "RB", "LT", "RT", "UP", "DOWN", "LEFT", "RIGHT", "START", "BACK", "LS", "RS"];

/// Decodes a USB input report into the shared button bitmask. Bluetooth reports use another layout and return None.
pub fn parse_sony(kind: Sony, r: &[u8]) -> Option<u16> {
    let (b1, b2, l2, r2) = match kind {
        Sony::Ds4 if r.len() >= 10 && r[0] == 1 => (r[5], r[6], r[8], r[9]),
        Sony::Ds5 if r.len() >= 10 && r[0] == 1 => (r[8], r[9], r[5], r[6]),
        _ => return None,
    };
    let mut m = 0u16;
    let mut set = |i: usize, on: bool| {
        if on {
            m |= 1 << i;
        }
    };
    set(0, b1 & 0x20 != 0);
    set(1, b1 & 0x40 != 0);
    set(2, b1 & 0x10 != 0);
    set(3, b1 & 0x80 != 0);
    set(4, b2 & 0x01 != 0);
    set(5, b2 & 0x02 != 0);
    set(6, l2 > 40);
    set(7, r2 > 40);
    let hat = b1 & 0x0F;
    set(8, matches!(hat, 7 | 0 | 1));
    set(9, matches!(hat, 3..=5));
    set(10, matches!(hat, 5..=7));
    set(11, matches!(hat, 1..=3));
    set(12, b2 & 0x20 != 0);
    set(13, b2 & 0x10 != 0);
    set(14, b2 & 0x40 != 0);
    set(15, b2 & 0x80 != 0);
    Some(m)
}

fn xinput_mask(p: &XINPUT_GAMEPAD) -> u16 {
    let w = p.wButtons;
    let mut m = 0u16;
    let map = [
        (XINPUT_GAMEPAD_A, 0),
        (XINPUT_GAMEPAD_B, 1),
        (XINPUT_GAMEPAD_X, 2),
        (XINPUT_GAMEPAD_Y, 3),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, 4),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, 5),
        (XINPUT_GAMEPAD_DPAD_UP, 8),
        (XINPUT_GAMEPAD_DPAD_DOWN, 9),
        (XINPUT_GAMEPAD_DPAD_LEFT, 10),
        (XINPUT_GAMEPAD_DPAD_RIGHT, 11),
        (XINPUT_GAMEPAD_START, 12),
        (XINPUT_GAMEPAD_BACK, 13),
        (XINPUT_GAMEPAD_LEFT_THUMB, 14),
        (XINPUT_GAMEPAD_RIGHT_THUMB, 15),
    ];
    for (flag, i) in map {
        if w.0 & flag.0 != 0 {
            m |= 1 << i;
        }
    }
    if p.bLeftTrigger > 40 {
        m |= 1 << 6;
    }
    if p.bRightTrigger > 40 {
        m |= 1 << 7;
    }
    m
}

#[derive(Default)]
struct PadStates {
    last: u16,
    connected: [bool; 4],
    ticks: u32,
}

impl PadStates {
    fn update(&mut self, mask: Option<u16>) -> Vec<Event> {
        let Some(mask) = mask else { return vec![] };
        let changed = mask ^ self.last;
        self.last = mask;
        (0..16).filter(|i| changed & (1 << i) != 0).map(|i| Event::Pad { name: NAMES[i], down: mask & (1 << i) != 0 }).collect()
    }

    /// Absent slots are slow to query, so they are only rechecked about every two seconds.
    fn poll(&mut self) -> Vec<Event> {
        self.ticks = self.ticks.wrapping_add(1);
        // With no controller the caller polls every 2 s (slow mode), so each of those polls is a rescan.
        let rescan = self.ticks % 120 == 1 || self.connected.iter().all(|c| !c);
        let mut mask = None;
        for i in 0..4u32 {
            if self.connected[i as usize] || rescan {
                let mut st = XINPUT_STATE::default();
                let ok = unsafe { XInputGetState(i, &mut st) } == ERROR_SUCCESS.0;
                self.connected[i as usize] = ok;
                if ok {
                    mask = Some(mask.unwrap_or(0) | xinput_mask(&st.Gamepad));
                }
            }
        }
        if mask.is_none() && self.connected.iter().all(|c| !c) && self.last != 0 && rescan {
            mask = Some(0);
        }
        self.update(mask)
    }
}

pub fn modifier_vk(vk: u32) -> Option<u8> {
    let v = VIRTUAL_KEY(vk as u16);
    if matches!(v, VK_CONTROL | VK_LCONTROL | VK_RCONTROL) {
        Some(1)
    } else if matches!(v, VK_SHIFT | VK_LSHIFT | VK_RSHIFT) {
        Some(2)
    } else if matches!(v, VK_MENU | VK_LMENU | VK_RMENU) {
        Some(4)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_flags_map_to_buttons() {
        assert_eq!(mouse_events(0x0001), vec![Event::Button { vk: 1, down: true }]);
        assert_eq!(mouse_events(0x0008), vec![Event::Button { vk: 2, down: false }]);
        assert_eq!(mouse_events(0x0100), vec![Event::Button { vk: 6, down: true }]);
        assert!(mouse_events(0).is_empty());
    }

    #[test]
    fn ds4_usb_report_decodes() {
        let mut r = [0u8; 16];
        r[0] = 1;
        r[5] = 0x28;
        r[6] = 0x01;
        r[9] = 200;
        let m = parse_sony(Sony::Ds4, &r).unwrap();
        assert!(m & 1 != 0, "cross maps to A");
        assert!(m & (1 << 4) != 0, "L1");
        assert!(m & (1 << 7) != 0, "R2");
        assert!(m & (1 << 8) == 0, "hat 8 is released");
    }

    #[test]
    fn ds5_usb_report_uses_its_own_layout() {
        let mut r = [0u8; 16];
        r[0] = 1;
        r[5] = 255;
        r[8] = 0x48;
        let m = parse_sony(Sony::Ds5, &r).unwrap();
        assert!(m & (1 << 6) != 0, "L2");
        assert!(m & (1 << 1) != 0, "circle maps to B");
    }

    #[test]
    fn bluetooth_reports_are_ignored() {
        let mut r = [0u8; 16];
        r[0] = 0x11;
        assert_eq!(parse_sony(Sony::Ds4, &r), None);
    }

    #[test]
    fn pad_diffs_only_report_changes() {
        let mut p = PadStates::default();
        assert_eq!(p.update(Some(1)), vec![Event::Pad { name: "A", down: true }]);
        assert!(p.update(Some(1)).is_empty());
        assert_eq!(p.update(Some(0)), vec![Event::Pad { name: "A", down: false }]);
        assert!(p.update(None).is_empty());
    }
}
