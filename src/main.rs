#![cfg_attr(not(test), windows_subsystem = "windows")]

mod anim;
mod app;
mod canvas;
mod clips;
mod games;
mod hud;
mod input;
mod model;
mod platform;
mod ram;
mod render;
mod nvenc;
mod replay;
mod server;
mod sys;
mod toast;
mod update;
mod webui;

use windows::core::w;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, LPARAM, WPARAM};
// (sys::control_class keeps the test copy's control window apart from the real one)
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

fn main() {
    // Elevated helper for the game overlay (FPS and sensors); it never opens a window.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--hud-host") {
        if let Some(pid) = args.get(2).and_then(|p| p.parse::<u32>().ok()) {
            hud::host_main(pid);
        }
        return;
    }
    // The copy that captures the screen for clips and recordings, started by `clips`.
    if args.get(1).map(String::as_str) == Some("--replay") {
        std::process::exit(replay::host_main());
    }
    // Elevated one-shot for "Memória RAM" when the program itself is not administrator.
    if args.get(1).map(String::as_str) == Some("--ram-clear") {
        std::process::exit(ram::helper_main(args.get(2).map(String::as_str).unwrap_or("full")));
    }
    // Started by an update: the old copy still holds the single-instance lock until it ends.
    if args.get(1).map(String::as_str) == Some("--updated") {
        if let Some(pid) = args.get(2).and_then(|p| p.parse::<u32>().ok()) {
            update::wait_for_old(pid);
        }
    }
    unsafe {
        // A test copy (background mode) has its own lock and never talks to the user's running program:
        // otherwise its launch would make the real copy open its window over a game.
        if sys::background() {
            let _guard = CreateMutexW(None, true, w!("Local\\CrosshairGreenDragonTestInstance"));
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return;
            }
            app::run();
            return;
        }
        // A second launch asks the running instance to open its window, then exits.
        let _guard = CreateMutexW(None, true, w!("Local\\CrosshairGreenDragonSingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(sys::control_class(), None) {
                let _ = PostMessageW(Some(h), app::WM_ACTIVATE_INSTANCE, WPARAM(0), LPARAM(0));
            }
            return;
        }
        app::run();
    }
}
