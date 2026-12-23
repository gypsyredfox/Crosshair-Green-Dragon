//! "Meus jogos": installed games (Steam and Epic on every drive, plus games added by hand), per-game options,
//! "always high priority" (IFEO), the per-game Windows settings and "prepare and play".
//! The game files are never changed.
use crate::sys;
use serde_json::{json, Value};
use std::path::Path;
use windows::Win32::Foundation::*;
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Threading::*;

const SCAN_PS: &str = include_str!("games-scan.ps1");
const TWEAKS_JSON: &str = include_str!("game_tweaks.json");
const IFEO: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options";
const LAYERS: &str = r"Software\Microsoft\Windows NT\CurrentVersion\AppCompatFlags\Layers";
const GPUPREF: &str = r"Software\Microsoft\DirectX\UserGpuPreferences";
const FSO_TOKEN: &str = "DISABLEDXMAXIMIZEDWINDOWEDMODE";
const FILE: &str = "games.json";

pub fn defaults() -> Value {
    json!({"avoidCore0": false, "physicalOnly": false, "clearRam": true, "preset": true, "high": true})
}

fn store() -> Value {
    let mut v = sys::load_json(FILE);
    if !v.is_object() {
        v = json!({});
    }
    if !v["extra"].is_array() {
        v["extra"] = json!([]);
    }
    if !v["prof"].is_object() {
        v["prof"] = json!({});
    }
    v
}

pub fn valid_exe(x: &str) -> bool {
    x.to_ascii_lowercase().ends_with(".exe") && !x.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\r', '\n'])
}

pub fn profiles() -> Value {
    let s = store();
    json!({"ev":"gamesProfiles","ok":true,"extra":s["extra"],"prof":s["prof"],"defaults":defaults(),"elevated":sys::is_elevated()})
}

pub fn profile_of(exe: &str) -> Value {
    let s = store();
    let mut p = defaults();
    if let Some(o) = s["prof"][exe.to_lowercase()].as_object() {
        for (k, v) in o {
            p[k] = v.clone();
        }
    }
    p
}

pub fn set_profile(exe: &str, patch: &Value) -> Value {
    if !valid_exe(exe) {
        return json!({"ev":"gameProfile","ok":false});
    }
    let mut s = store();
    let mut cur = profile_of(exe);
    if let Some(o) = patch.as_object() {
        for k in ["avoidCore0", "physicalOnly", "clearRam", "preset", "high"] {
            if let Some(v) = o.get(k) {
                cur[k] = json!(v.as_bool().unwrap_or(false));
            }
        }
    }
    s["prof"][exe.to_lowercase()] = cur.clone();
    sys::save_json(FILE, &s);
    json!({"ev":"gameProfile","ok":true,"exe":exe,"profile":cur})
}

pub fn add_exe(path: &str) -> Value {
    let p = Path::new(path);
    let exe = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    if !valid_exe(&exe) {
        return profiles();
    }
    let mut s = store();
    let list = s["extra"].as_array_mut().unwrap();
    if !list.iter().any(|g| g["path"].as_str().is_some_and(|x| x.eq_ignore_ascii_case(path))) {
        list.push(json!({"name": exe.trim_end_matches(".exe").trim_end_matches(".EXE"), "exe": exe, "path": path, "dir": p.parent().map(|d| d.display().to_string()), "launcher": "Adicionado", "priority": ifeo_on(&exe), "icon": icon_b64(path)}));
    }
    sys::save_json(FILE, &s);
    profiles()
}

pub fn remove_exe(path: &str) -> Value {
    let mut s = store();
    if let Some(list) = s["extra"].as_array_mut() {
        list.retain(|g| !g["path"].as_str().is_some_and(|x| x.eq_ignore_ascii_case(path)));
    }
    sys::save_json(FILE, &s);
    profiles()
}

/// Every game exe the program knows about (for the clips auto start).
pub fn known_exes(scanned: &[String]) -> Vec<String> {
    let mut v: Vec<String> = scanned.to_vec();
    if let Some(list) = store()["extra"].as_array() {
        v.extend(list.iter().filter_map(|g| g["exe"].as_str().map(str::to_lowercase)));
    }
    v
}

fn icon_b64(path: &str) -> Value {
    let (ok, out) = sys::run_ps(
        "Add-Type -AssemblyName System.Drawing; $i=[System.Drawing.Icon]::ExtractAssociatedIcon($env:CGD_FILE); $b=$i.ToBitmap(); $m=New-Object System.IO.MemoryStream; $b.Save($m,[System.Drawing.Imaging.ImageFormat]::Png); [Convert]::ToBase64String($m.ToArray())",
        &[("CGD_FILE", path)],
    );
    if ok && !out.is_empty() {
        json!(out)
    } else {
        Value::Null
    }
}

/// Scans Steam and Epic libraries. Slow (seconds): call from a worker thread.
pub fn scan() -> Value {
    let (ok, out) = sys::run_ps(SCAN_PS, &[]);
    let parsed: Option<Value> = ok.then(|| serde_json::from_str(out.lines().last().unwrap_or("")).ok()).flatten();
    match parsed {
        Some(v) => {
            let games = match &v["games"] {
                Value::Array(a) => Value::Array(a.clone()),
                Value::Object(_) => json!([v["games"].clone()]),
                _ => json!([]),
            };
            json!({"ev":"gamesScan","ok":true,"games":games})
        }
        None => json!({"ev":"gamesScan","ok":false,"error":"Não foi possível varrer as bibliotecas."}),
    }
}

fn ifeo_on(exe: &str) -> bool {
    matches!(sys::reg_get_dword(windows::Win32::System::Registry::HKEY_LOCAL_MACHINE, &format!(r"{IFEO}\{exe}\PerfOptions"), "CpuPriorityClass"), Some(3) | Some(4))
}

/// IFEO "CpuPriorityClass" rule: valid on every launch, even with this program closed. Needs administrator.
pub fn set_priority(exe: &str, on: bool) -> Value {
    if !valid_exe(exe) {
        return json!({"ev":"gamePriority","ok":false,"exe":exe,"error":"executável inválido"});
    }
    let key = format!(r"{IFEO}\{exe}\PerfOptions");
    let ok = if sys::is_elevated() {
        let root = windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
        if on {
            sys::reg_set_dword(root, &key, "CpuPriorityClass", 3)
        } else {
            sys::reg_delete(root, &key, "CpuPriorityClass")
        }
    } else {
        let args = if on {
            format!(r#"add "HKLM\{key}" /v CpuPriorityClass /t REG_DWORD /d 3 /f"#)
        } else {
            format!(r#"delete "HKLM\{key}" /v CpuPriorityClass /f"#)
        };
        match sys::run_elevated("reg.exe", &args, true) {
            Ok((code, _)) => code == 0 || (!on && code == 1),
            Err(e) => return json!({"ev":"gamePriority","ok":false,"exe":exe,"on":!on,"error":e}),
        }
    };
    let now = ifeo_on(exe);
    json!({"ev":"gamePriority","ok": ok && now == on,"exe":exe,"on":now,"error": if ok && now == on { Value::Null } else { json!("Não foi possível gravar a regra no Windows.") }})
}

fn valid_path(p: &str) -> bool {
    p.to_ascii_lowercase().ends_with(".exe") && Path::new(p).is_absolute() && Path::new(p).exists()
}

static HYBRID: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn hybrid_gpus() -> bool {
    *HYBRID.get_or_init(|| {
        let (_, out) = sys::run_ps(
            r"$v=@(Get-CimInstance Win32_VideoController | Where-Object { $_.PNPDeviceID -like 'PCI*' }); $i=@($v | Where-Object { $_.Name -match 'Intel\(R\) (UHD|Iris|HD) Graphics|Intel\(R\) Graphics|Radeon\(TM\) Graphics|AMD Radeon Graphics|Radeon Vega' }).Count -gt 0; $d=@($v | Where-Object { $_.Name -match 'NVIDIA|Radeon (RX|Pro)|Arc' }).Count -gt 0; [string]($i -and $d)",
            &[],
        );
        out.trim().eq_ignore_ascii_case("true")
    })
}

pub fn compat_state(path: &str) -> Value {
    if !valid_path(path) {
        return json!({"ev":"gameCompat","ok":false,"path":path});
    }
    let hk = windows::Win32::System::Registry::HKEY_CURRENT_USER;
    let fso = sys::reg_get_string(hk, LAYERS, path).is_some_and(|s| s.split_whitespace().any(|t| t == FSO_TOKEN));
    let gpu = sys::reg_get_string(hk, GPUPREF, path).is_some_and(|s| s.split(';').any(|p| p.trim() == "GpuPreference=2"));
    json!({"ev":"gameCompat","ok":true,"path":path,"fso":fso,"gpuHigh":gpu,"hybrid":hybrid_gpus()})
}

/// The token the "Compatibility" tab writes; other tokens are preserved.
pub fn set_fso(path: &str, on: bool) -> Value {
    if !valid_path(path) {
        return json!({"ev":"gameFso","ok":false});
    }
    let hk = windows::Win32::System::Registry::HKEY_CURRENT_USER;
    let cur = sys::reg_get_string(hk, LAYERS, path).unwrap_or_default();
    let mut toks: Vec<&str> = cur.split_whitespace().filter(|t| *t != "~" && *t != FSO_TOKEN).collect();
    if on {
        toks.push(FSO_TOKEN);
    }
    let ok = if toks.is_empty() { sys::reg_delete(hk, LAYERS, path) } else { sys::reg_set_string(hk, LAYERS, path, &format!("~ {}", toks.join(" "))) };
    json!({"ev":"gameFso","ok":ok,"path":path,"on":on})
}

/// "GpuPreference=2" in the Graphics settings list; other pairs are preserved.
pub fn set_gpu(path: &str, high: bool) -> Value {
    if !valid_path(path) {
        return json!({"ev":"gameGpu","ok":false});
    }
    let hk = windows::Win32::System::Registry::HKEY_CURRENT_USER;
    let cur = sys::reg_get_string(hk, GPUPREF, path).unwrap_or_default();
    let mut pairs: Vec<(String, String)> = cur
        .split(';')
        .filter_map(|p| p.split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .filter(|(k, _)| k != "GpuPreference")
        .collect();
    if high {
        pairs.push(("GpuPreference".into(), "2".into()));
    }
    let ok = if pairs.is_empty() {
        sys::reg_delete(hk, GPUPREF, path)
    } else {
        sys::reg_set_string(hk, GPUPREF, path, &(pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";") + ";"))
    };
    json!({"ev":"gameGpu","ok":ok,"path":path,"on":high})
}

// ---------- recommended game tweaks (same set as Green Dragon Tweaks' "Jogos & FPS") ----------
fn reg_op_on(o: &Value) -> bool {
    let root = sys::reg_root(o["root"].as_str().unwrap_or("HKCU"));
    let (path, name) = (o["path"].as_str().unwrap_or(""), o["name"].as_str().unwrap_or(""));
    match o["vtype"].as_str().unwrap_or("") {
        "DWord" => sys::reg_get_dword(root, path, name) == o["on"].as_u64().map(|v| v as u32),
        "String" => sys::reg_get_string(root, path, name).as_deref() == o["on"].as_str(),
        "Binary" => {
            let want: Vec<u8> = o["on"].as_array().map(|a| a.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect()).unwrap_or_default();
            sys::reg_get_binary(root, path, name).is_some_and(|b| b == want)
        }
        _ => true,
    }
}

fn reg_op_apply(o: &Value) -> bool {
    let root = sys::reg_root(o["root"].as_str().unwrap_or("HKCU"));
    let (path, name) = (o["path"].as_str().unwrap_or(""), o["name"].as_str().unwrap_or(""));
    match o["vtype"].as_str().unwrap_or("") {
        "DWord" => sys::reg_set_dword(root, path, name, o["on"].as_u64().unwrap_or(0) as u32),
        "String" => sys::reg_set_string(root, path, name, o["on"].as_str().unwrap_or("")),
        "Binary" => {
            let want: Vec<u8> = o["on"].as_array().map(|a| a.iter().filter_map(|b| b.as_u64().map(|b| b as u8)).collect()).unwrap_or_default();
            sys::reg_set_binary(root, path, name, &want)
        }
        _ => false,
    }
}

/// Applies the recommended game tweaks that are still off. Returns how many were applied.
pub fn apply_game_tweaks() -> Result<usize, String> {
    let list: Vec<Value> = serde_json::from_str(TWEAKS_JSON).map_err(|e| e.to_string())?;
    let mut applied = 0;
    let mut script = String::new();
    for t in &list {
        let ops = t["ops"].as_array().cloned().unwrap_or_default();
        if ops.iter().all(|o| o["kind"] == "registry") {
            if !ops.iter().all(reg_op_on) {
                if ops.iter().all(reg_op_apply) {
                    applied += 1;
                }
            }
        } else {
            for o in ops.iter().filter(|o| o["kind"] == "command") {
                let detect = o["detect"].as_str().unwrap_or("$false");
                let na = o["naIf"].as_str().unwrap_or("$false");
                let apply = o["apply"].as_array().map(|a| a.iter().filter_map(|s| s.as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
                script.push_str(&format!("try {{ if (-not ({na})) {{ if (-not ({detect})) {{ {apply}\n'APPLIED' }} }} }} catch {{}}\n"));
            }
        }
    }
    if !script.is_empty() {
        let (_, out) = sys::run_ps(&format!("$ErrorActionPreference='SilentlyContinue'\n{script}"), &[]);
        applied += out.lines().filter(|l| l.trim() == "APPLIED").count();
    }
    Ok(applied)
}

// ---------- memory ----------
/// Empties the standby list and working sets, like Green Dragon Tweaks. Only when already running as administrator.
fn clear_ram() -> bool {
    crate::ram::run_commands(&[2, 3, 4]).iter().any(|b| *b)
}

/// Affinity from the real core layout: without core 0 and/or one logical processor per physical core.
fn affinity_mask(avoid_core0: bool, physical_only: bool) -> usize {
    unsafe {
        let mut len = 0u32;
        let _ = GetLogicalProcessorInformation(None, &mut len);
        let n = len as usize / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        let mut buf = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); n.max(1)];
        if GetLogicalProcessorInformation(Some(buf.as_mut_ptr()), &mut len).is_err() {
            return 0;
        }
        let mut cores: Vec<usize> = buf.iter().filter(|i| i.Relationship == RelationProcessorCore).map(|i| i.ProcessorMask).collect();
        cores.sort_unstable();
        let mut mask = 0usize;
        for (i, m) in cores.iter().enumerate() {
            if avoid_core0 && i == 0 {
                continue;
            }
            mask |= if physical_only { m & m.wrapping_neg() } else { *m };
        }
        mask
    }
}

fn tune_when_running(exe: String, high: bool, mask: usize) {
    std::thread::spawn(move || {
        let lower = exe.to_lowercase();
        for _ in 0..90 {
            let found: Vec<u32> = sys::processes().into_iter().filter(|p| p.exe.to_lowercase() == lower).map(|p| p.pid).collect();
            if !found.is_empty() {
                std::thread::sleep(std::time::Duration::from_secs(3));
                for p in sys::processes().into_iter().filter(|p| p.exe.to_lowercase() == lower) {
                    unsafe {
                        if let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, p.pid) {
                            if high {
                                let _ = SetPriorityClass(h, HIGH_PRIORITY_CLASS);
                            }
                            if mask != 0 {
                                let _ = SetProcessAffinityMask(h, mask);
                            }
                            let _ = CloseHandle(h);
                        }
                    }
                }
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    });
}

/// "Preparar e jogar": frees memory, applies the missing game tweaks, opens the game and tunes it once it shows up.
pub fn launch(game: &Value) -> Value {
    let exe = game["exe"].as_str().unwrap_or("");
    if !valid_exe(exe) {
        return json!({"ev":"gameLaunched","ok":false,"error":"Jogo inválido."});
    }
    let prof = profile_of(exe);
    let on = |k: &str| prof[k].as_bool().unwrap_or(false);
    let mut steps: Vec<String> = vec![];
    if on("clearRam") {
        steps.push(if !sys::is_elevated() { "RAM: requer administrador".into() } else if clear_ram() { "RAM liberada".into() } else { "RAM: não foi possível liberar".into() });
    }
    if on("preset") {
        match apply_game_tweaks() {
            Ok(0) => steps.push("Ajustes de jogo já aplicados".into()),
            Ok(n) => steps.push(format!("{n} ajuste(s) de jogo aplicado(s)")),
            Err(e) => steps.push(format!("Ajustes: {e}")),
        }
    }
    let appid = game["appid"].as_str().unwrap_or("");
    let opened = if game["launcher"] == "Steam" && !appid.is_empty() && appid.chars().all(|c| c.is_ascii_digit()) {
        sys::shell_open(&format!("steam://rungameid/{appid}"), None)
    } else if let Some(p) = game["path"].as_str().filter(|p| Path::new(p).exists()) {
        sys::shell_open(p, game["dir"].as_str())
    } else {
        return json!({"ev":"gameLaunched","ok":false,"error":"Não encontrei o executável do jogo.","steps":steps});
    };
    if !opened {
        return json!({"ev":"gameLaunched","ok":false,"error":"Não foi possível abrir o jogo.","steps":steps});
    }
    steps.push("Jogo aberto".into());
    if on("high") || on("avoidCore0") || on("physicalOnly") {
        let mask = if on("avoidCore0") || on("physicalOnly") { affinity_mask(on("avoidCore0"), on("physicalOnly")) } else { 0 };
        tune_when_running(exe.to_string(), on("high"), mask);
        steps.push("Prioridade e núcleos serão ajustados assim que o jogo abrir".into());
    }
    json!({"ev":"gameLaunched","ok":true,"steps":steps})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_names_are_checked() {
        assert!(valid_exe("cs2.exe"));
        assert!(!valid_exe("..\\evil.exe"));
        assert!(!valid_exe("game"));
    }

    #[test]
    fn tweak_list_loads() {
        let list: Vec<Value> = serde_json::from_str(TWEAKS_JSON).unwrap();
        assert_eq!(list.len(), 11);
    }

    #[test]
    fn affinity_never_empty_by_default() {
        assert_ne!(affinity_mask(false, false), 0);
        assert_ne!(affinity_mask(false, true), 0);
    }
}
