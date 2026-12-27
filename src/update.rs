//! Mandatory update from the versions published on GitHub.
//! Every release carries the EXE and a versao.json (version, notes and the SHA-256 of the EXE). When a newer one
//! exists, the window shows a screen that only leaves by updating: closing the window then ends the program.
use crate::sys::{self, emit};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

const REPO: &str = "gypsyredfox/Crosshair-Green-Dragon";
/// Never rename: the copies already installed look for this file.
const ASSET: &str = "Crosshair-Green-Dragon.exe";
const EVERY: Duration = Duration::from_secs(30 * 60);
const RETRY: Duration = Duration::from_secs(3 * 60);

static PENDING: Mutex<Option<Value>> = Mutex::new(None);
static INSTALLING: AtomicBool = AtomicBool::new(false);

struct Release {
    version: String,
    sha256: String,
    raw: Value,
}

/// Version in use. CGD_FAKE_VERSION exists only to test the update.
pub fn version() -> String {
    std::env::var("CGD_FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

fn parts(s: &str) -> [u64; 3] {
    let mut out = [0; 3];
    for (o, p) in out.iter_mut().zip(s.trim().split('.')) {
        *o = p.parse().unwrap_or(0);
    }
    out
}

fn newer(new: &str, current: &str) -> bool {
    parts(new) > parts(current)
}

fn parse(text: &str) -> Result<Release, String> {
    let raw: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
    let version = raw["versao"].as_str().unwrap_or("").trim().to_string();
    let sha256 = raw["sha256"].as_str().unwrap_or("").trim().to_lowercase();
    // The version goes into the download address, so only digits and dots are accepted.
    if version.is_empty() || !version.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return Err("Versão nova com número inválido.".into());
    }
    if sha256.len() != 64 || !sha256.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("Versão nova sem soma de verificação.".into());
    }
    Ok(Release { version, sha256, raw })
}

/// A plain GitHub download, not the API (which only allows 60 requests an hour per internet address).
fn latest() -> Result<Release, String> {
    parse(&sys::download_text(&format!("https://github.com/{REPO}/releases/latest/download/versao.json"))?)
}

/// Checks shortly after the start and then every 30 minutes. Without internet the program works as usual.
pub fn watch() {
    // The test copy only checks when a test asks for it.
    if sys::background() && std::env::var("CGD_FAKE_VERSION").is_err() {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(1));
        loop {
            let wait = match latest() {
                Ok(r) => {
                    if newer(&r.version, &version()) {
                        let v = json!({"ev":"updateState","current":version(),"new":r.version,"notes":r.raw["notas"],"notesEn":r.raw["notasEn"]});
                        if let Ok(mut p) = PENDING.lock() {
                            *p = Some(v.clone());
                        }
                        emit(v);
                    }
                    EVERY
                }
                Err(_) => RETRY,
            };
            std::thread::sleep(wait);
        }
    });
}

/// What the page shows, once a newer version is known.
pub fn pending() -> Option<Value> {
    PENDING.lock().ok().and_then(|p| p.clone())
}

/// Downloads, checks and swaps the EXE, then starts the new one. On success the caller must end this process.
pub fn install() -> Value {
    if INSTALLING.swap(true, Ordering::SeqCst) {
        return json!({"ev":"updateBusy"});
    }
    match swap() {
        // INSTALLING stays on: the program is about to close.
        Ok(()) => json!({"ev":"updateDone"}),
        Err(e) => {
            INSTALLING.store(false, Ordering::SeqCst);
            json!({"ev":"updateFailed","error":e})
        }
    }
}

fn swap() -> Result<(), String> {
    let r = latest()?;
    if !newer(&r.version, &version()) {
        return Err("O programa já está na versão mais nova.".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let new = exe.with_extension("exe.new");
    let url = format!("https://github.com/{REPO}/releases/download/v{}/{ASSET}", r.version);
    let got = sys::download(&url, &new, |n, t| emit(json!({"ev":"updateProgress","n":n,"t":t})));
    let checked = got.and_then(|h| {
        if h == r.sha256 && starts_with_mz(&new) {
            Ok(())
        } else {
            Err("O arquivo baixado não confere com a soma SHA-256 oficial.".into())
        }
    });
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    // Windows lets a running EXE be renamed, not overwritten.
    let old = free_name(&exe);
    if let Err(e) = std::fs::rename(&exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(format!("Não consegui trocar o programa: {e}"));
    }
    let started = std::fs::rename(&new, &exe).and_then(|_| std::process::Command::new(&exe).args(["--updated", &std::process::id().to_string()]).env_remove("CGD_FAKE_VERSION").spawn());
    if let Err(e) = started {
        let _ = std::fs::remove_file(&exe);
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return Err(format!("Não consegui abrir a versão nova: {e}"));
    }
    Ok(())
}

/// Names the replaced program can take. More than one, because an earlier one may still be running under the first.
fn old_names(exe: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    (0..10).map(|n| exe.with_extension(if n == 0 { "exe.old".to_string() } else { format!("exe.old{n}") }))
}

fn free_name(exe: &Path) -> PathBuf {
    old_names(exe).find(|p| !p.exists() || std::fs::remove_file(p).is_ok()).unwrap_or_else(|| exe.with_extension("exe.old"))
}

fn starts_with_mz(p: &Path) -> bool {
    let mut b = [0u8; 2];
    std::fs::File::open(p).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_ok() && &b == b"MZ"
}

/// First thing in the new process: waits for the old one to end (it holds the single-instance lock).
pub fn wait_for_old(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, 30_000);
            let _ = CloseHandle(h);
        }
    }
}

/// Removes what an earlier update left. The elevated overlay helper can hold the old file a little longer.
pub fn clean_up() {
    std::thread::spawn(|| {
        // Up to 0.1.8 clips needed a download, kept here, and left a folder among the temporary files.
        let _ = std::fs::remove_dir_all(sys::tools_dir().join("ffmpeg"));
        let _ = std::fs::remove_dir_all(std::env::temp_dir().join("cgd-clips-buffer"));
        let Ok(exe) = std::env::current_exe() else { return };
        for _ in 0..40 {
            if old_names(&exe).filter(|p| p.exists()).all(|p| std::fs::remove_file(p).is_ok()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// The download page, offered when the automatic way fails.
pub fn open_page() {
    sys::shell_open(&format!("https://github.com/{REPO}/releases/latest"), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_in_use_is_skipped() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = std::env::temp_dir().join(format!("cgd-test-{}-old", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let exe = d.join("1. My Program.exe");
        assert_eq!(free_name(&exe), d.join("1. My Program.exe.old"));
        // Held without permission to delete, as Windows does with a program that is running.
        let held = std::fs::OpenOptions::new().write(true).create(true).truncate(true).share_mode(1).open(d.join("1. My Program.exe.old")).unwrap();
        assert_eq!(free_name(&exe), d.join("1. My Program.exe.old1"));
        drop(held);
        assert_eq!(free_name(&exe), d.join("1. My Program.exe.old"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("1.10.0", "1.9.9"));
        assert!(newer("0.1.2", "0.1.1"));
        assert!(!newer("0.1.1", "0.1.1"));
        assert!(!newer("1.1", "1.1.0"));
        assert!(!newer("1.0.9", "1.1.0"));
    }

    #[test]
    fn release_file_is_validated() {
        let ok = format!(r#"{{"versao":"1.2.3","sha256":"{:064X}","notas":"- a"}}"#, 10);
        let r = parse(&ok).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((r.version.as_str(), r.sha256.len()), ("1.2.3", 64));
        assert!(r.sha256.ends_with("0a"));
        assert!(parse(r#"{"versao":"1.2.3","sha256":"abc"}"#).is_err());
        assert!(parse(&ok.replace("1.2.3", "../x")).is_err());
        assert!(parse("<html>Not Found</html>").is_err());
    }
}
