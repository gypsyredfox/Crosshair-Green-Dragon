//! "Memória RAM": reduces the RAM cache the same way Green Dragon Tweaks does
//! (NtSetSystemInformation / SystemMemoryListInformation): working sets (2), modified page list (3)
//! and standby list (4). The automatic mode only purges the standby list (the cache), never the
//! games' working sets, so it does not cause hitches; it runs while a game is in front and the free
//! memory falls under the chosen limit, at most once every 30 s.

use crate::sys;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const FILE: &str = "ram.json";
const MEMORY_LIST: i32 = 0x50; // SystemMemoryListInformation
const MIN_GAP_SECS: u64 = 30;
pub const LIMITS_MB: [u64; 5] = [512, 1024, 2048, 4096, 8192];

static CONFIG: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);
static LAST_AUTO: AtomicU64 = AtomicU64::new(0);
static AUTO_COUNT: AtomicU64 = AtomicU64::new(0);

// ---------- settings ----------
pub fn config() -> Value {
    if let Some(c) = CONFIG.lock().ok().and_then(|g| g.clone()) {
        return c;
    }
    let mut c = json!({"auto": false, "minFreeMb": 1024});
    if let Some(o) = sys::load_json(FILE).as_object() {
        if let Some(b) = o.get("auto").and_then(Value::as_bool) {
            c["auto"] = json!(b);
        }
        if let Some(n) = o.get("minFreeMb").and_then(Value::as_u64).filter(|n| LIMITS_MB.contains(n)) {
            c["minFreeMb"] = json!(n);
        }
    }
    if let Ok(mut g) = CONFIG.lock() {
        *g = Some(c.clone());
    }
    c
}

pub fn set_config(p: &Value) -> Value {
    let mut c = config();
    if let Some(b) = p["auto"].as_bool() {
        c["auto"] = json!(b);
    }
    if let Some(n) = p["minFreeMb"].as_u64().filter(|n| LIMITS_MB.contains(n)) {
        c["minFreeMb"] = json!(n);
    }
    sys::save_json(FILE, &c);
    if let Ok(mut g) = CONFIG.lock() {
        *g = Some(c.clone());
    }
    c
}

// ---------- reading ----------
fn status() -> (u64, u64, u32) {
    unsafe {
        let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        if GlobalMemoryStatusEx(&mut m).is_ok() {
            (m.ullTotalPhys, m.ullAvailPhys, m.dwMemoryLoad)
        } else {
            (0, 0, 0)
        }
    }
}

type NtQuery = extern "system" fn(i32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
type NtSet = extern "system" fn(i32, *mut i32, u32) -> i32;
type RtlAdjust = extern "system" fn(u32, u8, u8, *mut u8) -> i32;

unsafe fn ntdll<T>(name: windows::core::PCSTR) -> Option<T> {
    let m = windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("ntdll.dll")).ok()?;
    let f = windows::Win32::System::LibraryLoader::GetProcAddress(m, name)?;
    Some(std::mem::transmute_copy(&f))
}

/// Bytes in the standby list (the cache Windows keeps of files and programs already closed). None without the right to read it.
fn standby_bytes() -> Option<u64> {
    // SYSTEM_MEMORY_LIST_INFORMATION: 5 counters, then PageCountByPriority[8] (the standby list), all ULONG_PTR.
    let mut info = [0usize; 22];
    unsafe {
        let q: NtQuery = ntdll(windows::core::s!("NtQuerySystemInformation"))?;
        let mut len = 0u32;
        if q(MEMORY_LIST, info.as_mut_ptr().cast(), std::mem::size_of_val(&info) as u32, &mut len) != 0 {
            return None;
        }
    }
    let pages: usize = info[5..13].iter().sum();
    Some(pages as u64 * 4096)
}

pub fn state() -> Value {
    let (total, avail, load) = status();
    json!({"ev":"ramState","ok":true,"total":total,"avail":avail,"load":load,"standby":standby_bytes(),
        "elevated":sys::is_elevated(),"config":config(),"autoCount":AUTO_COUNT.load(Ordering::Relaxed),"limits":LIMITS_MB})
}

// ---------- clearing ----------
/// Runs the given memory-list commands in this process. Needs administrator. Returns which ones succeeded.
pub fn run_commands(cmds: &[i32]) -> Vec<bool> {
    unsafe {
        let (Some(adjust), Some(set)) = (ntdll::<RtlAdjust>(windows::core::s!("RtlAdjustPrivilege")), ntdll::<NtSet>(windows::core::s!("NtSetSystemInformation"))) else {
            return vec![false; cmds.len()];
        };
        let mut prev = 0u8;
        adjust(13, 1, 0, &mut prev); // SeProfileSingleProcessPrivilege
        adjust(5, 1, 0, &mut prev); // SeIncreaseQuotaPrivilege
        cmds.iter().map(|&c| {
            let mut c = c;
            set(MEMORY_LIST, &mut c, 4) == 0
        }).collect()
    }
}

/// "--ram-clear full|standby": the elevated copy started by `clear` when this one is not administrator.
pub fn helper_main(mode: &str) -> i32 {
    let cmds: &[i32] = if mode == "standby" { &[4] } else { &[2, 3, 4] };
    let r = run_commands(cmds);
    r.iter().enumerate().fold(0, |code, (i, ok)| if *ok { code } else { code | (1 << i) })
}

/// "Liberar agora": working sets, modified pages and standby list, like the Green Dragon Tweaks button.
pub fn clear_now() -> Value {
    let (_, before, _) = status();
    let sb0 = standby_bytes();
    let parts = if sys::is_elevated() {
        run_commands(&[2, 3, 4])
    } else {
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        match sys::run_elevated(&exe, "--ram-clear full", true) {
            Ok((code, _)) => (0..3).map(|i| code & (1 << i) == 0).collect(),
            Err(e) => return json!({"ev":"ramCleared","ok":false,"error":e}),
        }
    };
    if !parts.iter().any(|b| *b) {
        return json!({"ev":"ramCleared","ok":false,"error":"O Windows não deixou liberar a memória (falta o privilégio de administrador)."});
    }
    std::thread::sleep(std::time::Duration::from_millis(800));
    let (_, after, _) = status();
    json!({"ev":"ramCleared","ok":true,"workingSets":parts[0],"modifiedList":parts[1],"standbyList":parts[2],
        "beforeBytes":before,"afterBytes":after,"freedBytes":after.saturating_sub(before),
        "standbyBefore":sb0,"standbyAfter":standby_bytes(),"state":state()})
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Whether the automatic purge should run now (pure, so it can be tested).
pub fn auto_due(auto: bool, in_game: bool, elevated: bool, avail: u64, min_free_mb: u64, since_last: u64) -> bool {
    auto && in_game && elevated && avail < min_free_mb * 1024 * 1024 && since_last >= MIN_GAP_SECS
}

/// Called from the housekeeping timer. Only the standby list; never asks for UAC (that would drop a fullscreen game).
pub fn auto_tick(in_game: bool) -> bool {
    let c = config();
    let (_, avail, _) = status();
    let last = LAST_AUTO.load(Ordering::Relaxed);
    let now = now_secs();
    if !auto_due(c["auto"].as_bool().unwrap_or(false), in_game, sys::is_elevated(), avail, c["minFreeMb"].as_u64().unwrap_or(1024), now.saturating_sub(last)) {
        return false;
    }
    LAST_AUTO.store(now, Ordering::Relaxed);
    let ok = run_commands(&[4]).first().copied().unwrap_or(false);
    if ok {
        AUTO_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_purge_only_in_game_elevated_low_memory_and_spaced() {
        let mb = 1024 * 1024;
        assert!(auto_due(true, true, true, 500 * mb, 1024, 31));
        assert!(!auto_due(false, true, true, 500 * mb, 1024, 31), "option off");
        assert!(!auto_due(true, false, true, 500 * mb, 1024, 31), "no game in front");
        assert!(!auto_due(true, true, false, 500 * mb, 1024, 31), "never asks for UAC");
        assert!(!auto_due(true, true, true, 2048 * mb, 1024, 31), "enough free memory");
        assert!(!auto_due(true, true, true, 500 * mb, 1024, 10), "at most every 30 s");
    }

    #[test]
    fn memory_status_is_readable() {
        let (total, avail, _) = status();
        assert!(total > 0 && avail > 0 && avail <= total);
    }
}
