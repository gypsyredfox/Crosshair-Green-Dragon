//! Application state and behavior. Everything runs on the UI thread; other threads only post messages.
use crate::anim::{self, Applied, Runner};
use crate::input::{self, Event};
use crate::model::*;
use crate::platform::{self, Display, Overlay};
use crate::render::{self, Global, Renderer};
use crate::server::{self, GameEvent, Server, Shared};
use crate::webui;
use crate::{clips, games, hud, ram, sys, toast};
use std::sync::Mutex;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tiny_skia::Pixmap;
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const TIMER_ANIM: usize = 1;
const TIMER_HOUSE: usize = 2;
const TIMER_PAD: usize = 3;
const TIMER_HUD: usize = 4;
const TIMER_TOAST: usize = 5;
const HK_OVERLAY: i32 = 101;
const HK_CLIP_SAVE: i32 = 102;
const HK_CLIP_REC: i32 = 103;
/// The overlay helper is started once per session and shared with worker threads.
static HOST: Mutex<hud::Host> = Mutex::new(hud::Host::new());
const WM_TRAY: u32 = WM_APP + 1;
const WM_GAME_EVENT: u32 = WM_APP + 2;
pub const WM_ACTIVATE_INSTANCE: u32 = WM_APP + 3;
const FRAME_MS: u32 = 16;
/// Controller polling while none is connected.
const PAD_IDLE_MS: u32 = 2000;
/// Seconds away from any game before "pausar fora dos jogos" stops the clip buffer.
const AWAY_PAUSE_SECS: u64 = 60;
/// Folder and registry name used before the program was renamed.
const OLD_FOLDER: &str = "DragonSight";
const SAVE_DELAY_TICKS: u32 = 2;
const VK_ESCAPE: u32 = 0x1B;

struct App {
    cfg: Config,
    ctl: HWND,
    overlay: Overlay,
    renderer: Renderer,
    canvas: Option<Pixmap>,
    current: Crosshair,
    runners: Vec<Runner>,
    editing: Option<Crosshair>,
    temp: Option<Crosshair>,
    manual_hide: bool,
    hold_hide: bool,
    hold_show: bool,
    saved_toggled: bool,
    saved_hold: bool,
    game_fg: bool,
    /// Window of the game in front, when it fills the recorded (primary) screen.
    game_hwnd: Option<isize>,
    fg_exe: String,
    auto_from: Option<String>,
    displays: Vec<Display>,
    keys: [bool; 256],
    fire_down: bool,
    aim_down: bool,
    mouse_on: bool,
    capture: Option<String>,
    reader: input::Reader,
    started: Instant,
    last_tick: Instant,
    anim_timer: bool,
    dirty: u32,
    spin_ticks: u32,
    server: Option<Server>,
    shared: Arc<Shared>,
    server_error: String,
    rng: u64,
    /// Whether Windows accepted the last capture-exclusion request.
    capture_ok: bool,
    hud: Option<hud::HudWindow>,
    game_exes: Vec<String>,
    scanned_games: Vec<String>,
    hotkeys: Value,
    /// Program hotkeys as (WM_HOTKEY id, held_mods bits, vk), matched against raw input.
    hk_binds: Vec<(i32, u8, u32)>,
    house_ticks: u32,
    /// Controller polling at full rate (a controller is connected) or slow.
    pad_fast: bool,
    /// On-screen notice (created the first time one is shown).
    toast: Option<toast::Toast>,
    /// The HUD was hidden because no game is in front ("only in game").
    hud_away: bool,
    /// Since when no game has been in front (for "pausar fora dos jogos", which waits a minute).
    away_since: Option<Instant>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Skips the call on re-entry: nested message pumps can deliver input while the state is borrowed.
fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
}

fn data_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(base).join("CrosshairGreenDragon")
}

fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// Moves the data of a previous program name to the current folder. Existing data is never overwritten.
fn migrate_dir(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<bool> {
    if !old.is_dir() || new.exists() {
        return Ok(false);
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(old, new)?;
    Ok(true)
}

fn migrate_old_name() {
    if let Ok(base) = std::env::var("APPDATA") {
        let _ = migrate_dir(&PathBuf::from(base).join(OLD_FOLDER), &data_dir());
    }
    // This folder only holds the browser cache, which is recreated when needed.
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        let _ = std::fs::remove_dir_all(PathBuf::from(base).join(OLD_FOLDER));
    }
    platform::remove_old_autostart();
}

fn load_config() -> Config {
    let Ok(text) = std::fs::read_to_string(config_path()) else { return Config::default() };
    match serde_json::from_str::<Config>(&text) {
        Ok(mut c) => {
            if c.profiles.is_empty() {
                c.profiles.push(Profile::default());
            }
            if c.crosshairs.is_empty() {
                c.crosshairs = presets();
            }
            c
        }
        Err(_) => {
            // An unreadable file is kept for recovery instead of being overwritten.
            let _ = std::fs::rename(config_path(), data_dir().join("config.invalid.json"));
            Config::default()
        }
    }
}

impl App {
    fn profile(&self) -> &Profile {
        let id = &self.cfg.active_profile;
        self.cfg.profiles.iter().find(|p| &p.id == id).unwrap_or(&self.cfg.profiles[0])
    }

    fn profile_mut(&mut self) -> &mut Profile {
        let id = self.cfg.active_profile.clone();
        let i = self.cfg.profiles.iter().position(|p| p.id == id).unwrap_or(0);
        &mut self.cfg.profiles[i]
    }

    fn display(&self) -> Display {
        self.displays
            .iter()
            .find(|d| d.id == self.cfg.display)
            .or_else(|| self.displays.iter().find(|d| d.primary))
            .or(self.displays.first())
            .cloned()
            .unwrap_or(Display { id: String::new(), label: String::new(), x: 0, y: 0, w: 1920, h: 1080, dpi: 96, primary: true })
    }

    fn by_id(&self, id: &str) -> Option<Crosshair> {
        self.cfg.crosshairs.iter().find(|c| c.id == id).cloned()
    }

    fn wanted_crosshair(&self) -> Crosshair {
        if let Some(c) = &self.editing {
            return c.clone();
        }
        if self.saved_hold || self.saved_toggled {
            if let Some(c) = self.by_id(&self.cfg.binds.aim_saved_id) {
                return c;
            }
        }
        if let Some(c) = &self.temp {
            return c.clone();
        }
        self.by_id(&self.profile().crosshair_id).or_else(|| self.cfg.crosshairs.first().cloned()).unwrap_or_default()
    }

    fn should_show(&self) -> bool {
        if self.hold_hide {
            return false;
        }
        if self.editing.is_some() || self.hold_show {
            return true;
        }
        if self.cfg.only_in_game && !self.game_fg {
            return false;
        }
        !self.manual_hide
    }

    fn sync_crosshair(&mut self) {
        let want = self.wanted_crosshair();
        if want != self.current {
            let same_shape = want.layers.iter().map(|l| &l.anim).eq(self.current.layers.iter().map(|l| &l.anim));
            let images_same = want.layers.iter().map(|l| &l.image).eq(self.current.layers.iter().map(|l| &l.image));
            if !images_same {
                self.renderer.clear_cache();
            }
            self.current = want;
            if !same_shape {
                self.runners = vec![Runner::default(); self.current.layers.len()];
            }
            for (l, r) in self.current.layers.iter().zip(self.runners.iter_mut()) {
                if l.anim.on() && l.anim.trigger == "auto" && !r.playing {
                    r.press(&l.anim);
                }
            }
            self.publish_stream();
        }
    }

    fn publish_stream(&mut self) {
        if !self.shared.stream_on.load(Ordering::Relaxed) {
            return;
        }
        let size = self.profile().size;
        let current = self.current.clone();
        if let Some(pm) = render::to_pixmap(&mut self.renderer, &current, size, &[], 0.0) {
            if let (Ok(png), Ok(mut slot)) = (pm.encode_png(), self.shared.png.lock()) {
                *slot = png;
            }
            self.shared.version.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn applied(&self) -> Vec<Applied> {
        self.current
            .layers
            .iter()
            .zip(self.runners.iter())
            .map(|(l, r)| if l.anim.on() && self.cfg.animations { anim::evaluate(&l.anim, r.t) } else { Applied::default() })
            .collect()
    }

    fn modifiers(&self) -> Global {
        let m = &self.cfg.randomizer;
        let t = self.started.elapsed().as_secs_f32();
        if self.temp.is_none() {
            return Global::default();
        }
        Global {
            rotation: if m.m_spin { t * 360.0 } else { 0.0 },
            alpha: if m.m_flicker { (t * 2.0).sin().abs().max(0.08) } else { 1.0 },
            scale: if m.m_big { 2.0 } else { 1.0 },
            hue: if m.m_rainbow { (t * 90.0) % 360.0 } else { 0.0 },
        }
    }

    fn needs_ticks(&self) -> bool {
        if !self.overlay.is_visible() {
            return false;
        }
        let g = self.temp.is_some() && {
            let m = &self.cfg.randomizer;
            m.m_spin || m.m_flicker || m.m_rainbow
        };
        let gif = self.current.layers.iter().any(|l| l.visible && l.image.frames.len() > 1);
        g || gif || (self.cfg.animations && self.runners.iter().any(|r| r.playing))
    }

    fn update_timer(&mut self) {
        let want = self.needs_ticks();
        if want != self.anim_timer {
            unsafe {
                if want {
                    SetTimer(Some(self.ctl), TIMER_ANIM, FRAME_MS, None);
                    self.last_tick = Instant::now();
                } else {
                    let _ = KillTimer(Some(self.ctl), TIMER_ANIM);
                }
            }
            self.anim_timer = want;
        }
    }

    /// Draws and presents one frame, or hides the overlay. Nothing runs here while the crosshair is idle.
    fn refresh(&mut self) {
        self.sync_crosshair();
        self.sync_mouse();
        self.shared.visible.store(self.should_show(), Ordering::Relaxed);
        if !self.should_show() {
            self.overlay.hide();
            self.update_timer();
            return;
        }
        let d = self.display();
        let dpi = if self.cfg.ignore_dpi { 1.0 } else { d.dpi as f32 / 96.0 };
        let p = self.profile().clone();
        let size = p.size.clamp(0.01, 10.0) * dpi;
        let g = self.modifiers();
        let big = g.scale > 1.0;
        let (mut w, mut h) = render::canvas_for(&self.current, size, big);
        if self.cfg.limit_size {
            w = w.min(d.w.max(16) as u32 & !1);
            h = h.min(d.h.max(16) as u32 & !1);
        }
        if self.canvas.as_ref().map(|c| (c.width(), c.height())) != Some((w, h)) {
            self.canvas = Pixmap::new(w, h);
        }
        let fx = self.applied();
        let elapsed = self.started.elapsed().as_secs_f32() * 1000.0;
        let bias = render::center_bias(&self.current, size);
        let pl = placement(&d, p.x, p.y, w, h, bias);
        if let Some(mut pm) = self.canvas.take() {
            pm.fill(tiny_skia::Color::TRANSPARENT);
            self.renderer.draw(&mut pm, &self.current, pl.cx, pl.cy, size, &fx, g, elapsed);
            self.overlay.present(&pm, pl.x, pl.y);
            self.canvas = Some(pm);
        }
        self.update_timer();
    }

    fn tick(&mut self) {
        let dt = self.last_tick.elapsed().as_secs_f32() * 1000.0;
        self.last_tick = Instant::now();
        for (l, r) in self.current.layers.iter().zip(self.runners.iter_mut()) {
            if l.anim.on() {
                r.tick(&l.anim, dt);
            }
        }
        self.refresh();
    }

    fn anim_button(&mut self, trigger: &str, down: bool) {
        if !self.cfg.animations {
            return;
        }
        for (l, r) in self.current.layers.iter().zip(self.runners.iter_mut()) {
            if l.anim.on() && l.anim.trigger == trigger {
                if down {
                    r.press(&l.anim);
                } else {
                    r.release(&l.anim);
                }
            }
        }
        self.last_tick = Instant::now();
        self.refresh();
    }

    fn reload_key(&mut self) {
        for (l, r) in self.current.layers.iter().zip(self.runners.iter_mut()) {
            r.reload(&l.anim);
        }
        self.refresh();
    }

    fn aim_action(&mut self, down: bool) {
        match self.cfg.binds.aim_action.as_str() {
            "toggle" if down => self.manual_hide = !self.manual_hide,
            "hideHold" => self.hold_hide = down,
            "showHold" => self.hold_show = down,
            "toggleSaved" if down => self.saved_toggled = !self.saved_toggled,
            "showSavedHold" => self.saved_hold = down,
            _ => {}
        }
        self.refresh();
    }

    /// Whether any shortcut or animation in use depends on a mouse button.
    fn needs_mouse(&self) -> bool {
        let b = &self.cfg.binds;
        let m = |x: &Bind| input::is_mouse(x.key);
        let animated = |t: &str| self.cfg.animations && self.current.layers.iter().any(|l| l.anim.on() && l.anim.trigger == t);
        self.capture.is_some()
            || (m(&b.fire) && animated("fire"))
            || (m(&b.aim) && (animated("aim") || !matches!(b.aim_action.as_str(), "" | "none")))
            || (b.toggle_enabled && m(&b.toggle))
            || [&b.reload, &b.spin, &b.next, &b.prev].into_iter().any(m)
            || self.cfg.crosshairs.iter().any(|c| m(&c.bind))
            || self.hk_binds.iter().any(|(_, _, vk)| input::is_mouse(*vk))
    }

    fn sync_mouse(&mut self) {
        let want = self.needs_mouse();
        if want != self.mouse_on {
            self.mouse_on = want;
            input::listen_mouse(self.ctl, want);
            if !want {
                // A button let go from here on would never be seen.
                for vk in [1, 2, 4, 5, 6] {
                    self.keys[vk] = false;
                }
                self.fire_down &= !input::is_mouse(self.cfg.binds.fire.key);
                self.aim_down &= !input::is_mouse(self.cfg.binds.aim.key);
            }
        }
    }

    fn held_mods(&self) -> u8 {
        let k = &self.keys;
        (if k[0x11] || k[0xA2] || k[0xA3] { 1 } else { 0 }) | (if k[0x10] || k[0xA0] || k[0xA1] { 2 } else { 0 }) | (if k[0x12] || k[0xA4] || k[0xA5] { 4 } else { 0 })
    }

    fn set_position(&mut self, x: f32, y: f32) {
        let p = self.profile_mut();
        p.x = x.clamp(-2000.0, 2000.0);
        p.y = y.clamp(-2000.0, 2000.0);
        self.dirty = SAVE_DELAY_TICKS;
        self.post_status();
        self.refresh();
    }

    fn shortcut_nudge(&mut self, vk: u32) -> bool {
        if self.held_mods() != 6 {
            return false;
        }
        let (x, y) = (self.profile().x, self.profile().y);
        let d = match (self.cfg.move_shortcut.as_str(), vk) {
            ("arrows", 0x26) | ("wasd", 0x57) => Some((0.0, 1.0)),
            ("arrows", 0x28) | ("wasd", 0x53) => Some((0.0, -1.0)),
            ("arrows", 0x25) | ("wasd", 0x41) => Some((-1.0, 0.0)),
            ("arrows", 0x27) | ("wasd", 0x44) => Some((1.0, 0.0)),
            _ => None,
        };
        if let Some((dx, dy)) = d {
            self.set_position(x + dx, y + dy);
            return true;
        }
        if self.cfg.size_shortcut {
            let delta = match vk {
                0xBB | 0x6B => 0.05,
                0xBD | 0x6D => -0.05,
                _ => return false,
            };
            let p = self.profile_mut();
            p.size = ((p.size + delta) * 100.0).round() / 100.0;
            p.size = p.size.clamp(0.01, 10.0);
            self.dirty = SAVE_DELAY_TICKS;
            self.post_status();
            self.refresh();
            return true;
        }
        false
    }

    fn matches(&self, b: &Bind, vk: u32) -> bool {
        b.key != 0 && b.key == vk && (self.held_mods() & b.mods) == b.mods
    }

    fn on_event(&mut self, e: Event) {
        match e {
            Event::Button { vk, down } => {
                if vk >= 256 {
                    return;
                }
                let was = self.keys[vk as usize];
                self.keys[vk as usize] = down;
                let edge = was != down;

                if let Some(mode) = self.capture.clone() {
                    if mode == "key" && down && edge {
                        if vk == VK_ESCAPE {
                            self.capture = None;
                            self.post(json!({"ev":"captured","cancelled":true}));
                        } else if input::modifier_vk(vk).is_none() {
                            self.capture = None;
                            let mods = self.held_mods();
                            self.post(json!({"ev":"captured","key":vk,"mods":mods}));
                        }
                    } else if mode == "pad" && down && edge && vk == VK_ESCAPE {
                        self.capture = None;
                        self.post(json!({"ev":"captured","cancelled":true}));
                    }
                    return;
                }
                if down && edge && input::modifier_vk(vk).is_none() {
                    let held = self.held_mods();
                    for (id, _, _) in self.hk_binds.iter().filter(|(_, m, k)| *m == held && *k == vk) {
                        // Posted, not run here: the handlers re-enter the app state this call holds.
                        unsafe {
                            let _ = PostMessageW(Some(self.ctl), WM_HOTKEY, WPARAM(*id as usize), LPARAM(0));
                        }
                    }
                }
                if down && self.shortcut_nudge(vk) {
                    return;
                }
                if edge {
                    self.action_edges(vk, None, down);
                }
            }
            Event::Pad { name, down } => {
                if self.capture.as_deref() == Some("pad") {
                    if down {
                        self.capture = None;
                        self.post(json!({"ev":"captured","pad":name}));
                    }
                    return;
                }
                self.action_edges(0, Some(name), down);
            }
        }
    }

    fn action_edges(&mut self, vk: u32, pad: Option<&str>, down: bool) {
        let hit = |s: &Self, b: &Bind| match pad {
            Some(p) => !b.pad.is_empty() && b.pad == p,
            None => s.matches(b, vk),
        };
        let binds = self.cfg.binds.clone();
        if hit(self, &binds.fire) && self.fire_down != down {
            self.fire_down = down;
            self.anim_button("fire", down);
        }
        if hit(self, &binds.aim) && self.aim_down != down {
            self.aim_down = down;
            self.anim_button("aim", down);
            self.aim_action(down);
        }
        if !down {
            return;
        }
        if hit(self, &binds.reload) {
            self.reload_key();
        }
        if binds.toggle_enabled && hit(self, &binds.toggle) {
            self.manual_hide = !self.manual_hide;
            self.post_status();
            self.refresh();
            let on = !self.manual_hide;
            let name = self.current.name.clone();
            self.notify(toast::Notice { title: if on { "Mira ligada".into() } else { "Mira desligada".into() }, sub: name, kind: toast::Kind::Info, hold_ms: toast::SHORT_MS });
        }
        for (b, step) in [(&binds.next, 1i32), (&binds.prev, -1)] {
            if (b.key != 0 || !b.pad.is_empty()) && hit(self, b) {
                self.cycle(step);
            }
        }
        if hit(self, &binds.spin) {
            self.spin();
        }
        let shortcut = self.cfg.crosshairs.iter().find(|c| hit(self, &c.bind)).map(|c| c.id.clone());
        if let Some(id) = shortcut {
            self.activate(&id);
        }
    }

    /// Next (+1) or previous (-1) crosshair among the favorites, or among all when none is a favorite; shows its name.
    fn cycle(&mut self, step: i32) {
        let ids = cycle_list(&self.cfg.crosshairs);
        if ids.is_empty() {
            return;
        }
        let cur = self.profile().crosshair_id.clone();
        let next = cycle_next(&ids, &cur, step);
        let pos = ids.iter().position(|i| *i == next).unwrap_or(0) + 1;
        let favs = self.cfg.crosshairs.iter().any(|c| c.favorite);
        self.activate(&next);
        let name = self.by_id(&next).map(|c| c.name).unwrap_or_default();
        let sub = format!("Mira {pos} de {}{}", ids.len(), if favs { " · favoritas" } else { "" });
        self.notify(toast::Notice { title: name, sub, kind: toast::Kind::Info, hold_ms: toast::SHORT_MS });
    }

    /// Shows an on-screen notice (if the user keeps them on) and tells the page, which tests read.
    fn notify(&mut self, n: toast::Notice) {
        let c = clips::config();
        self.post(json!({"ev":"toastShown","title":n.title,"sub":n.sub,"kind":format!("{:?}", n.kind),"enabled":c["toast"]}));
        if !c["toast"].as_bool().unwrap_or(true) {
            return;
        }
        if self.toast.is_none() {
            self.toast = toast::Toast::new().ok();
        }
        let corner = c["toastCorner"].as_str().unwrap_or("top-right").to_string();
        if let Some(t) = self.toast.as_mut() {
            t.set_hidden_from_capture(self.cfg.hide_from_capture);
            if t.show(n, &corner) {
                unsafe {
                    SetTimer(Some(self.ctl), TIMER_TOAST, FRAME_MS, None);
                }
            }
        }
    }

    /// Notice for a clip or recording result (from the hotkeys, the page or the buffer).
    fn notify_clip(&mut self, ev: &str, r: &Value) {
        let ok = r["ok"].as_bool().unwrap_or(false);
        if r["busy"].as_bool().unwrap_or(false) {
            return;
        }
        let low = r["lowDiskGb"].as_f64().map(|g| format!(" · pouco espaço: {g:.1} GB livres")).unwrap_or_default();
        let name = r["file"].as_str().map(|f| f.rsplit(['\\', '/']).next().unwrap_or(f).trim_end_matches(".mp4").to_string()).unwrap_or_default();
        let n = match (ev, ok, r["recording"].as_bool()) {
            ("clipSaved", true, _) => toast::Notice {
                title: "Clipe salvo".into(),
                sub: format!("{} s · {}p {} fps · {name}{low}", r["seconds"].as_u64().unwrap_or(0), r["height"].as_u64().unwrap_or(0), r["fps"].as_u64().unwrap_or(60)),
                kind: toast::Kind::Ok,
                hold_ms: toast::HOLD_MS,
            },
            ("clipRecorded", true, Some(true)) => toast::Notice {
                title: "Gravação iniciada".into(),
                sub: format!("{} para parar{low}", r["hkRec"].as_str().unwrap_or("Alt+End").replace("Control", "Ctrl")),
                kind: toast::Kind::Rec,
                hold_ms: toast::HOLD_MS,
            },
            ("clipRecorded", true, _) => {
                let s = r["seconds"].as_u64().unwrap_or(0);
                toast::Notice { title: "Gravação salva".into(), sub: format!("{}:{:02} · {name}", s / 60, s % 60), kind: toast::Kind::Ok, hold_ms: toast::HOLD_MS }
            }
            (_, _, _) => toast::Notice {
                title: if ev == "clipSaved" { "Falha ao salvar o clipe".into() } else { "Falha na gravação".into() },
                sub: r["error"].as_str().unwrap_or("Erro desconhecido.").to_string(),
                kind: toast::Kind::Error,
                hold_ms: toast::HOLD_MS,
            },
        };
        self.notify(n);
    }

    fn activate(&mut self, id: &str) {
        self.temp = None;
        self.profile_mut().crosshair_id = id.to_string();
        self.dirty = SAVE_DELAY_TICKS;
        self.post_status();
        self.refresh();
    }

    fn rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn rand_range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (self.rand() % 10_000) as f32 / 10_000.0 * (hi - lo)
    }

    fn generate(&mut self) -> Crosshair {
        const COLORS: [&str; 8] = ["#00FF7F", "#FF5D73", "#4CC9F0", "#FFD166", "#C77DFF", "#FFFFFF", "#00F5D4", "#F15BB5"];
        const STYLES: [&str; 6] = ["rect", "tee", "triangle", "chevronIn", "chevronOut", "arc"];
        let mut l = Layer::default();
        let color = COLORS[(self.rand() % 8) as usize].to_string();
        l.lines.style = STYLES[(self.rand() % 6) as usize].into();
        l.lines.arms = [3, 4, 4, 4, 6][(self.rand() % 5) as usize];
        l.lines.color = color.clone();
        l.lines.length = self.rand_range(4.0, 14.0).round();
        l.lines.thickness = self.rand_range(1.0, 4.0).round();
        l.lines.gap = self.rand_range(2.0, 10.0).round();
        l.dot.enabled = self.rand() % 2 == 0;
        l.dot.color = color;
        l.dot.diameter = self.rand_range(2.0, 5.0).round();
        if self.rand() % 3 == 0 {
            l.anim.enabled = true;
            l.anim.stages = vec![Stage { duration: 90, fx: Fx { gap: self.rand_range(3.0, 8.0).round(), ..Default::default() }, ..Default::default() }];
        }
        Crosshair { id: format!("gen{}", self.rand()), name: "Sorteada".into(), crisp: true, layers: vec![l], ..Default::default() }
    }

    fn spin(&mut self) {
        let r = self.cfg.randomizer.clone();
        let saved = r.use_saved && !self.cfg.crosshairs.is_empty();
        let pick_saved = saved && (!r.use_generated || self.rand() % 2 == 0);
        let chosen = if pick_saved {
            let i = (self.rand() % self.cfg.crosshairs.len() as u64) as usize;
            self.cfg.crosshairs[i].clone()
        } else {
            self.generate()
        };
        let payload = json!({"ev":"spin","crosshair":chosen.clone(),"seconds":r.spin_seconds,"sounds":r.sounds});
        self.temp = Some(chosen);
        self.spin_ticks = 0;
        self.post(payload);
        self.refresh();
    }

    /// A game came to the front or left it (from the foreground event, no polling).
    fn game_focus_changed(&mut self, in_game: bool) {
        // HUD "só durante o jogo": hidden at once on Alt+Tab, back when the game is in front again.
        let only = hud::config()["onlyInGame"].as_bool().unwrap_or(false);
        if only && !in_game && self.hud.as_ref().is_some_and(|h| h.visible) {
            if let Some(h) = self.hud.as_mut() {
                h.hide();
            }
            self.hud_away = true;
        } else if in_game && self.hud_away {
            // Hidden windows are not painted by the timer; this draws and shows it again.
            self.hud_away = false;
            self.paint_hud_force();
        }
        // Clip buffer paused outside games comes back as soon as a game is in front.
        if in_game && clips::is_paused() {
            worker(|| json!({"ev":"clipsChanged","state":{"resumed":clips::game_focus(true)}}));
        }
    }

    fn check_foreground(&mut self) {
        let fg = platform::foreground();
        let own = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        self.game_hwnd = None;
        if fg.exe.is_empty() || fg.exe.eq_ignore_ascii_case(&own) || fg.exe.to_ascii_lowercase().contains("msedgewebview2") {
            return;
        }
        let name = exe_name(&fg.exe);
        let listed = self.cfg.custom_games.iter().chain(self.cfg.profiles.iter().flat_map(|p| p.exes.iter())).any(|g| exe_name(g).eq_ignore_ascii_case(&name));
        let heuristic = fg.covers_monitor && !platform::is_system_exe(&fg.exe);
        let is_game = listed || heuristic;
        let mut changed = is_game != self.game_fg;
        self.game_fg = is_game;
        self.game_hwnd = (is_game && fg.on_primary).then_some(fg.hwnd);
        if is_game {
            self.away_since = None;
        } else if self.away_since.is_none() {
            self.away_since = Some(Instant::now());
        }
        if changed {
            self.game_focus_changed(is_game);
        }

        if is_game && fg.exe != self.fg_exe {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let entry = RecentGame { name: name.clone(), exe_path: fg.exe.clone(), last_seen: now };
            self.cfg.recent_games.retain(|g| !g.exe_path.eq_ignore_ascii_case(&fg.exe));
            self.cfg.recent_games.insert(0, entry);
            self.cfg.recent_games.truncate(12);
            self.dirty = SAVE_DELAY_TICKS;
            changed = true;
        }
        self.fg_exe = fg.exe;

        if self.cfg.profile_detection {
            let target = self.cfg.profiles.iter().find(|p| p.exes.iter().any(|e| exe_name(e).eq_ignore_ascii_case(&name))).map(|p| p.id.clone());
            match target {
                Some(id) if id != self.cfg.active_profile => {
                    if self.auto_from.is_none() {
                        self.auto_from = Some(self.cfg.active_profile.clone());
                    }
                    self.cfg.active_profile = id;
                    changed = true;
                }
                None => {
                    if let Some(prev) = self.auto_from.take() {
                        self.cfg.active_profile = prev;
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if changed {
            self.post_status();
            self.refresh();
        }
    }

    /// No game in front for a while (a quick Alt+Tab does not count).
    fn away_from_games(&self) -> bool {
        !self.game_fg && self.away_since.is_none_or(|t| t.elapsed().as_secs() >= UPDATE_AWAY_SECS)
    }

    fn housekeeping(&mut self) {
        self.house_ticks = self.house_ticks.wrapping_add(1);
        // "Pausar fora dos jogos": a minute away from any game (a quick Alt+Tab keeps the buffer and its last minutes).
        // Only when the pause will really happen: while recording (or with the option off) nothing changes,
        // and a clipsChanged every tick made the Clipes page redraw itself once a second.
        if self.away_since.is_some_and(|t| t.elapsed().as_secs() >= AWAY_PAUSE_SECS) && clips::is_running() && !clips::is_paused() && clips::can_pause() {
            std::thread::spawn(|| {
                if clips::game_focus(false) {
                    sys::emit(json!({"ev":"clipsChanged","state":{"paused":true}}));
                }
            });
        }
        // "Memória RAM" automatic: purge the standby cache while a game is in front and free memory is low.
        if self.house_ticks % 5 == 0 && self.game_fg && ram::config()["auto"].as_bool().unwrap_or(false) {
            std::thread::spawn(|| {
                if ram::auto_tick(true) {
                    sys::emit(ram::state());
                }
            });
        }
        if self.house_ticks % 6 == 0 {
            let exes = self.game_exes.clone();
            let game = self.game_hwnd;
            std::thread::spawn(move || {
                // One at a time: a change of capture takes longer than the interval between checks.
                static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if BUSY.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                let a = clips::check_alive() | clips::heal(game);
                let b = clips::auto_watch(&exes);
                // Capture the user left on comes back by itself if it stopped (driver reset, display change).
                let c = clips::keep_on() && clips::installed() && !clips::is_running() && !clips::is_paused() && clips::resume_buffer()["ok"].as_bool().unwrap_or(false);
                BUSY.store(false, std::sync::atomic::Ordering::SeqCst);
                if a || b || c {
                    sys::emit(json!({"ev":"clipsChanged","state":clips::state()}));
                }
            });
        }
        self.sync_mouse();
        self.overlay.top();
        sys::give_back_foreground();
        self.check_foreground();
        if self.dirty > 0 {
            self.dirty -= 1;
            if self.dirty == 0 {
                self.save();
            }
        }
        let r = &self.cfg.randomizer;
        if r.auto_spin && r.auto_seconds > 0 {
            self.spin_ticks += 1;
            if self.spin_ticks >= r.auto_seconds {
                self.spin();
            }
        }
    }

    fn save(&self) {
        let _ = std::fs::create_dir_all(data_dir());
        if let Ok(text) = serde_json::to_vec(&self.cfg) {
            let tmp = data_dir().join("config.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(tmp, config_path());
            }
        }
    }

    fn post(&self, v: Value) {
        webui::post(v.to_string());
    }

    fn status(&self) -> Value {
        let i = &self.cfg.integrations;
        json!({
            "ev": "status",
            "hidden": self.manual_hide,
            "visible": self.overlay.is_visible(),
            "gameForeground": self.game_fg,
            "foregroundExe": self.fg_exe,
            "activeProfile": self.cfg.active_profile,
            "x": self.profile().x,
            "y": self.profile().y,
            "size": self.profile().size,
            "crosshairId": self.profile().crosshair_id,
            "streamUrl": format!("http://127.0.0.1:{}/", i.streamer_port),
            "serverRunning": self.server.is_some(),
            "serverError": self.server_error,
            "recentGames": self.cfg.recent_games,
            "captureOk": self.capture_ok,
        })
    }

    fn post_status(&self) {
        self.post(self.status());
    }

    fn apply_config(&mut self, previous: &Config) {
        if previous.launch_on_startup != self.cfg.launch_on_startup {
            platform::set_autostart(self.cfg.launch_on_startup || clips::keep_on());
        }
        if previous.hide_from_capture != self.cfg.hide_from_capture {
            if let Some(h) = &self.hud {
                h.set_hidden_from_capture(false);
            }
            self.capture_ok = self.overlay.set_hidden_from_capture(self.cfg.hide_from_capture);
        }
        if previous.controller != self.cfg.controller {
            input::register(self.ctl, self.cfg.controller);
            unsafe {
                if self.cfg.controller {
                    SetTimer(Some(self.ctl), TIMER_PAD, FRAME_MS, None);
                } else {
                    let _ = KillTimer(Some(self.ctl), TIMER_PAD);
                }
            }
        }
        self.sync_server();
        self.dirty = SAVE_DELAY_TICKS;
        self.refresh();
    }

    fn sync_server(&mut self) {
        let i = self.cfg.integrations.clone();
        if i.cs2_enabled && i.cs2_token.is_empty() {
            self.cfg.integrations.cs2_token = format!("{:016x}", self.rand());
        }
        let wanted = i.streamer_enabled || i.cs2_enabled;
        self.shared.stream_on.store(i.streamer_enabled, Ordering::Relaxed);
        self.shared.cs2_on.store(i.cs2_enabled, Ordering::Relaxed);
        if let Ok(mut t) = self.shared.cs2_token.lock() {
            *t = self.cfg.integrations.cs2_token.clone();
        }
        let restart = self.server.as_ref().map(|s| s.port) != Some(i.streamer_port);
        if !wanted {
            self.server = None;
        } else if restart {
            self.server = None;
            let ctl = self.ctl.0 as isize;
            let notify = Arc::new(move |e: GameEvent| unsafe {
                let code = match e {
                    GameEvent::Kill => 0,
                    GameEvent::Death => 1,
                    GameEvent::RoundEnd => 2,
                };
                let _ = PostMessageW(Some(HWND(ctl as *mut _)), WM_GAME_EVENT, WPARAM(code), LPARAM(0));
            });
            match Server::start(i.streamer_port, self.shared.clone(), notify) {
                Ok(s) => {
                    self.server = Some(s);
                    self.server_error.clear();
                }
                Err(e) => self.server_error = e.to_string(),
            }
        }
        if i.streamer_enabled {
            self.publish_stream();
        }
    }

    fn on_game_event(&mut self, code: usize) {
        let i = &self.cfg.integrations;
        let fire = match code {
            0 => i.cs2_on_kill,
            1 => i.cs2_on_death,
            _ => i.cs2_on_round,
        };
        if fire {
            self.spin();
        }
    }

    fn apply_cursor(&mut self, msg: &Value) -> bool {
        let c = &self.cfg.cursor;
        let (size, hot_x, hot_y, types, zoom) = (c.size.clamp(16, 256), c.hot_x, c.hot_y, c.types.clone(), c.zoom);
        let id = msg["crosshairId"].as_str().map(str::to_string).unwrap_or_else(|| c.crosshair_id.clone());
        let Some(ch) = self.by_id(&id) else { return false };
        let Some(pm) = cursor_image(&mut self.renderer, &ch, size, zoom) else { return false };
        let Some(icon) = platform::make_cursor(&pm, hot_x.min(size - 1), hot_y.min(size - 1)) else { return false };
        let list = if types.is_empty() { ALL_CURSORS.to_vec() } else { types };
        platform::apply_system_cursor(icon, &list);
        true
    }

    fn handle(&mut self, msg: &Value) {
        match msg["cmd"].as_str().unwrap_or("") {
            "ready" => {
                self.displays = platform::displays();
                self.post(json!({"ev":"init","config":self.cfg,"displays":self.displays,"version":crate::update::version(),"defaults":Config::default().crosshairs}));
                self.post_status();
                if let Some(p) = webui::page_to_restore() {
                    self.post(json!({"ev":"goto","page":p}));
                }
                if let Some(u) = crate::update::pending() {
                    self.post(u);
                }
            }
            "updateInstall" => worker(crate::update::install),
            "updatePage" => crate::update::open_page(),
            "patch" => {
                let previous = self.cfg.clone();
                if let Ok(mut v) = serde_json::to_value(&self.cfg) {
                    merge(&mut v, &msg["patch"]);
                    match serde_json::from_value::<Config>(v) {
                        Ok(c) => {
                            self.cfg = c;
                            if self.cfg.profiles.is_empty() {
                                self.cfg.profiles.push(Profile::default());
                            }
                            self.apply_config(&previous);
                        }
                        Err(e) => self.post(json!({"ev":"error","message":e.to_string()})),
                    }
                }
                self.post_status();
            }
            "preview" => {
                if let Ok(c) = serde_json::from_value::<Crosshair>(msg["crosshair"].clone()) {
                    let zoom = msg["zoom"].as_f64().unwrap_or(4.0).clamp(0.25, 64.0) as f32;
                    let t = msg["t"].as_f64().map(|t| t as f32);
                    let fx: Vec<Applied> = c.layers.iter().map(|l| match t {
                        Some(t) if l.anim.on() => anim::evaluate(&l.anim, t),
                        _ => Applied::default(),
                    }).collect();
                    let elapsed = self.started.elapsed().as_secs_f32() * 1000.0;
                    let seq = msg["seq"].clone();
                    let boxes: Vec<Option<[f32; 4]>> = c.layers.iter().enumerate().map(|(i, l)| render::layer_bounds(l, &fx[i])).collect();
                    let parts: Vec<Vec<Value>> = c
                        .layers
                        .iter()
                        .enumerate()
                        .map(|(i, l)| render::layer_parts(l, &fx[i]).into_iter().map(|(p, b)| { let mut v = part_json(p); v["box"] = json!(b); v }).collect())
                        .collect();
                    if let Some(pm) = render::to_pixmap(&mut self.renderer, &c, zoom, &fx, elapsed) {
                        if let Ok(png) = pm.encode_png() {
                            self.post(json!({"ev":"preview","png":B64.encode(png),"w":pm.width(),"h":pm.height(),"zoom":zoom,"bias":render::center_bias(&c, zoom),"boxes":boxes,"parts":parts,"seq":seq,"tag":msg["tag"],"total":c.layers.iter().map(|l| anim::total_ms(&l.anim)).fold(0.0, f32::max)}));
                        }
                    }
                    if msg["live"].as_bool().unwrap_or(false) {
                        self.editing = Some(c);
                        self.refresh();
                    }
                }
            }
            "hit" => {
                if let Ok(c) = serde_json::from_value::<Crosshair>(msg["crosshair"].clone()) {
                    let (x, y) = (msg["x"].as_f64().unwrap_or(0.0) as f32, msg["y"].as_f64().unwrap_or(0.0) as f32);
                    let zoom = msg["zoom"].as_f64().unwrap_or(8.0).clamp(1.0, 64.0) as f32;
                    let layer = render::hit_test(&mut self.renderer, &c, x, y, zoom);
                    let part = layer.and_then(|i| render::part_at(&c.layers[i], x, y, 4.0 / zoom)).map(part_json);
                    self.post(json!({"ev":"hit","layer":layer,"part":part,"token":msg["token"]}));
                }
            }
            "endPreview" => {
                self.editing = None;
                self.refresh();
            }
            "activate" => {
                if let Some(id) = msg["id"].as_str() {
                    self.activate(id);
                }
            }
            "setHidden" => {
                self.manual_hide = msg["hidden"].as_bool().unwrap_or(false);
                self.post_status();
                self.refresh();
            }
            "capture" => {
                self.capture = msg["mode"].as_str().map(str::to_string);
                self.sync_mouse();
            }
            "cancelCapture" => self.capture = None,
            "sim" => {
                let down = msg["down"].as_bool().unwrap_or(false);
                match msg["what"].as_str().unwrap_or("") {
                    "reload" => self.reload_key(),
                    w => self.anim_button(w, down),
                }
            }
            "spin" => self.spin(),
            // Same as the next/previous crosshair shortcuts (used by the page and the tests).
            "cycle" => self.cycle(if msg["step"].as_i64().unwrap_or(1) < 0 { -1 } else { 1 }),
            "clearSpin" => {
                self.temp = None;
                self.refresh();
            }
            "keepSpin" => {
                if let Some(mut c) = self.temp.take() {
                    if !self.cfg.crosshairs.iter().any(|k| k.id == c.id) {
                        c.name = msg["name"].as_str().unwrap_or("Sorteada").to_string();
                        self.cfg.crosshairs.push(c.clone());
                    }
                    self.activate(&c.id);
                    self.post(json!({"ev":"crosshairs","crosshairs":self.cfg.crosshairs}));
                }
            }
            "export" => {
                if let Ok(c) = serde_json::from_value::<Crosshair>(msg["crosshair"].clone()) {
                    let kind = msg["kind"].as_str().unwrap_or("svg");
                    let size = self.cfg.cursor.size.clamp(16, 256);
                    let zoom = self.cfg.cursor.zoom;
                    let data = match kind {
                        "png" => render::to_pixmap(&mut self.renderer, &c, 4.0, &[], 0.0).and_then(|p| p.encode_png().ok()),
                        "cur" => cursor_image(&mut self.renderer, &c, size, zoom).and_then(|p| render::to_cur(&p, self.cfg.cursor.hot_x as u16, self.cfg.cursor.hot_y as u16)),
                        _ => Some(render::to_svg(&c).into_bytes()),
                    };
                    if let Some(d) = data {
                        self.post(json!({"ev":"export","kind":kind,"name":c.name,"data":B64.encode(d)}));
                    }
                }
            }
            "cursorPreview" => {
                let c = self.cfg.cursor.clone();
                let id = msg["crosshairId"].as_str().unwrap_or(&c.crosshair_id).to_string();
                if let Some(ch) = self.by_id(&id) {
                    let side = c.size.clamp(16, 256);
                    if let Some(png) = cursor_image(&mut self.renderer, &ch, side, c.zoom).and_then(|p| p.encode_png().ok()) {
                        self.post(json!({"ev":"cursorPreview","png":B64.encode(png),"size":side}));
                    }
                }
            }
            "cursorApply" => {
                let ok = self.apply_cursor(msg);
                self.post(json!({"ev":"cursorApplied","ok":ok}));
            }
            "cursorReset" => {
                platform::reset_system_cursors();
                self.post(json!({"ev":"cursorApplied","ok":true,"reset":true}));
            }
            "displays" => {
                self.displays = platform::displays();
                self.post(json!({"ev":"displays","displays":self.displays}));
                self.refresh();
            }
            "cs2Install" => {
                let i = &self.cfg.integrations;
                let text = server::cs2_cfg_text(i.streamer_port, &i.cs2_token);
                let written = platform::steam_cs2_cfg_dir().and_then(|d| {
                    let path = d.join("gamestate_integration_crosshairgreendragon.cfg");
                    std::fs::write(&path, &text).ok().map(|_| path.display().to_string())
                });
                self.post(json!({"ev":"cs2Installed","path":written,"text":text}));
            }
            "resetAll" => {
                let previous = self.cfg.clone();
                self.cfg = Config::default();
                self.apply_config(&previous);
                self.post(json!({"ev":"init","config":self.cfg,"displays":self.displays,"version":crate::update::version(),"defaults":Config::default().crosshairs}));
                self.post_status();
            }
            other => self.handle_tool(other, msg),
        }
    }
}

// ---------- game tools: Meus jogos, Overlay de jogo, Clipes ----------
/// RegisterHotKey modifier bits (Alt 1, Ctrl 2, Shift 4) to `held_mods` bits (Ctrl 1, Shift 2, Alt 4).
fn hotkey_mods_to_held(mods: u32) -> u8 {
    (if mods & 2 != 0 { 1 } else { 0 }) | (if mods & 4 != 0 { 2 } else { 0 }) | (if mods & 1 != 0 { 4 } else { 0 })
}

fn worker(f: impl FnOnce() -> Value + Send + 'static) {
    std::thread::spawn(move || sys::emit(f()));
}

impl App {
    fn register_hotkeys(&mut self) {
        unsafe {
            for id in [HK_OVERLAY, HK_CLIP_SAVE, HK_CLIP_REC] {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey(Some(self.ctl), id);
            }
        }
        // Read from raw input instead of RegisterHotKey: never refused because another program (NVIDIA's Alt+V,
        // for example) reserved the same combination, never swallows the key from the game, and allows a single key.
        let mut binds = Vec::new();
        let mut reg = |id: i32, key: &str| -> bool {
            let Some((mods, vk)) = sys::parse_hotkey(key) else { return false };
            binds.push((id, hotkey_mods_to_held(mods), vk));
            true
        };
        let o = hud::config();
        let c = clips::config();
        let overlay = reg(HK_OVERLAY, o["hotkey"].as_str().unwrap_or(""));
        let (save, rec) = if clips::installed() { (reg(HK_CLIP_SAVE, c["hkSave"].as_str().unwrap_or("")), reg(HK_CLIP_REC, c["hkRec"].as_str().unwrap_or(""))) } else { (false, false) };
        self.hk_binds = binds;
        self.hotkeys = json!({"overlay":overlay,"save":save,"rec":rec});
    }

    /// Games known to the program (scan + added by hand): clips auto start and the FPS overlay use this list.
    fn refresh_known_games(&mut self) {
        self.game_exes = games::known_exes(&self.scanned_games);
        hud::write_known_games(&self.game_exes);
    }

    fn hud_state(&mut self) -> Value {
        let running = HOST.lock().map(|mut h| h.running()).unwrap_or(false);
        let declined = HOST.lock().map(|h| h.declined).unwrap_or(false);
        json!({"ev":"hudState","open":self.hud.as_ref().is_some_and(|h| h.visible),"config":hud::config(),"fpsReady":hud::fps_ready(),"sensorsReady":hud::sensors_ready(),
            "fpsVersion":hud::PM_VERSION,"helper":running,"declined":declined,"elevated":sys::is_elevated(),"hotkeyOk":self.hotkeys["overlay"]})
    }

    fn paint_hud(&mut self) {
        if let Some(h) = self.hud.as_mut().filter(|h| h.visible) {
            h.render(&hud::config(), &hud::readings());
        }
    }

    fn toggle_hud(&mut self) {
        // While hidden for being outside a game, the shortcut turns it off for good.
        if std::mem::take(&mut self.hud_away) {
            unsafe {
                let _ = KillTimer(Some(self.ctl), TIMER_HUD);
            }
            let s = self.hud_state();
            self.post(s);
            return;
        }
        if self.hud.as_ref().is_some_and(|h| h.visible) {
            if let Some(h) = self.hud.as_mut() {
                h.hide();
            }
            unsafe {
                let _ = KillTimer(Some(self.ctl), TIMER_HUD);
            }
        } else {
            if self.hud.is_none() {
                self.hud = hud::HudWindow::new().ok();
                if let Some(h) = &self.hud {
                    h.set_hidden_from_capture(false);
                }
            }
            self.paint_hud_force();
            unsafe {
                // Once a second: the panel's clock and readings change at that pace, and unchanged frames are skipped.
                SetTimer(Some(self.ctl), TIMER_HUD, 1000, None);
            }
            self.start_helper(false);
        }
        let s = self.hud_state();
        self.post(s);
    }

    fn paint_hud_force(&mut self) {
        if let Some(h) = self.hud.as_mut() {
            h.render(&hud::config(), &hud::readings());
        }
    }

    /// Downloads the components if needed and starts the elevated helper once (one UAC prompt per session).
    fn start_helper(&mut self, retry: bool) {
        // Automated tests run the overlay without the administrator prompt.
        if std::env::var_os("CGD_NO_HELPER").is_some() {
            return;
        }
        let skip =HOST.lock().map(|mut h| h.running() || (h.declined && !retry)).unwrap_or(true);
        if skip {
            return;
        }
        worker(|| {
            if let Err(e) = hud::ensure_components() {
                return json!({"ev":"hudHelper","ok":false,"error":e});
            }
            match HOST.lock().map(|mut h| h.start()) {
                Ok(Ok(())) => json!({"ev":"hudHelper","ok":true}),
                Ok(Err(e)) => json!({"ev":"hudHelper","ok":false,"error":e}),
                Err(_) => json!({"ev":"hudHelper","ok":false}),
            }
        });
    }

    /// Results from worker threads: some update state here, all reach the page.
    fn on_bus(&mut self, v: Value) {
        if let Some(w) = v["r"]["warning"].as_str() {
            self.post(json!({"ev":"error","message":w}));
        }
        match v["ev"].as_str().unwrap_or("") {
            "gamesScan" => {
                self.scanned_games = v["games"].as_array().map(|a| a.iter().filter_map(|g| g["exe"].as_str().map(str::to_lowercase)).collect()).unwrap_or_default();
                self.refresh_known_games();
            }
            "clipsInstalled" => self.register_hotkeys(),
            "clipSaved" | "clipRecorded" => {
                let ev = v["ev"].as_str().unwrap_or("").to_string();
                self.notify_clip(&ev, &v["r"]);
            }
            "clipsChanged" => platform::set_autostart(self.cfg.launch_on_startup || clips::keep_on()),
            "hudHelper" => {
                let s = self.hud_state();
                self.post(s);
            }
            _ => {}
        }
        self.post(v);
    }

    fn handle_tool(&mut self, cmd: &str, msg: &Value) {
        let s = |k: &str| msg[k].as_str().unwrap_or("").to_string();
        match cmd {
            // Meus jogos
            "gamesProfiles" => self.post(games::profiles()),
            "gamesScan" => worker(games::scan),
            "gameSetProfile" => self.post(games::set_profile(&s("exe"), &msg["patch"])),
            "gameRemove" => {
                let v = games::remove_exe(&s("path"));
                self.refresh_known_games();
                self.post(v);
            }
            "gamePriority" => {
                let (exe, on) = (s("exe"), msg["on"].as_bool().unwrap_or(false));
                worker(move || games::set_priority(&exe, on));
            }
            "gameCompat" => {
                let p = s("path");
                worker(move || games::compat_state(&p));
            }
            "gameFso" => self.post(games::set_fso(&s("path"), msg["on"].as_bool().unwrap_or(false))),
            "gameGpu" => self.post(games::set_gpu(&s("path"), msg["on"].as_bool().unwrap_or(false))),
            "gameLaunch" => {
                let g = msg["game"].clone();
                worker(move || games::launch(&g));
            }
            // Memória RAM
            "ramState" => self.post(ram::state()),
            "ramClear" => worker(ram::clear_now),
            "ramConfig" => {
                ram::set_config(&msg["patch"]);
                self.post(ram::state());
            }
            // Overlay de jogo
            "hudState" => {
                let v = self.hud_state();
                self.post(v);
            }
            "hudToggle" => self.toggle_hud(),
            "hudConfig" => {
                let before = hud::config();
                let c = hud::set_config(&msg["patch"]);
                let mut hotkey_ok = true;
                if c["hotkey"] != before["hotkey"] {
                    self.register_hotkeys();
                    hotkey_ok = self.hotkeys["overlay"].as_bool().unwrap_or(false);
                    if !hotkey_ok {
                        hud::set_config(&json!({"hotkey": before["hotkey"]}));
                        self.register_hotkeys();
                    }
                }
                self.paint_hud();
                self.post(json!({"ev":"hudConfig","config":hud::config(),"hotkeyOk":hotkey_ok}));
            }
            "hudInstall" => worker(|| match hud::ensure_components() {
                Ok(()) => json!({"ev":"hudInstalled","ok":true}),
                Err(e) => json!({"ev":"hudInstalled","ok":false,"error":e}),
            }),
            "hudHelper" => self.start_helper(true),
            // Clipes
            "clipsState" => self.post(json!({"ev":"clipsState","state":clips::state(),"hotkeys":self.hotkeys,"list":clips::list()})),
            "clipsInstall" => worker(clips::install),
            "clipsConfig" => {
                let before = clips::config();
                let c = clips::set_config(&msg["patch"]);
                for k in ["hkSave", "hkRec"] {
                    if let Some(want) = msg["patch"][k].as_str() {
                        if c[k].as_str() != Some(want) {
                            self.post(json!({"ev":"error","message":format!("A tecla {} não pode ser usada como atalho. Escolha outra combinação.", want.replace("Control", "Ctrl"))}));
                        }
                    }
                }
                if c["hkSave"] != before["hkSave"] || c["hkRec"] != before["hkRec"] {
                    self.register_hotkeys();
                }
                let changed = ["buffer", "quality", "fps", "res", "audio", "mic"].iter().any(|k| c[k] != before[k]);
                if changed && clips::state()["running"].as_bool().unwrap_or(false) {
                    worker(|| {
                        clips::stop_buffer();
                        let r = clips::start_buffer();
                        json!({"ev":"clipsChanged","state":clips::state(),"r":r})
                    });
                }
                self.post(json!({"ev":"clipsConfig","state":clips::state(),"hotkeys":self.hotkeys}));
            }
            "clipsToggle" => worker(|| {
                // The user's choice is remembered until the user changes it.
                let r = if clips::is_running() {
                    clips::set_keep_on(false);
                    clips::stop_buffer()
                } else {
                    let r = clips::start_buffer();
                    if r["ok"].as_bool().unwrap_or(false) {
                        clips::set_keep_on(true);
                    }
                    r
                };
                json!({"ev":"clipsChanged","state":clips::state(),"r":r})
            }),
            "clipsSave" => worker(|| json!({"ev":"clipSaved","r":clips::save_clip()})),
            // "Testar aviso": the clip-saved notice with sample values, without recording anything.
            "toastTest" => {
                let c = clips::config();
                let sample = json!({"ok":true,"seconds":c["buffer"],"height":clips::sample_height(),"fps":c["fps"],"file":"Clipe de exemplo.mp4"});
                self.notify_clip("clipSaved", &sample);
            }
            "clipsRecord" => worker(|| json!({"ev":"clipRecorded","r":clips::toggle_record()})),
            "clipsList" => self.post(json!({"ev":"clipsList","list":clips::list()})),
            "clipsMics" => worker(clips::mics),
            "clipsPlay" => {
                let f = s("file");
                if clips::inside_folder(&f) && std::path::Path::new(&f).exists() {
                    sys::shell_open(&f, None);
                }
            }
            "clipsOpen" => {
                let f = s("file");
                if f.is_empty() {
                    let folder = clips::config()["folder"].as_str().unwrap_or("").to_string();
                    let _ = std::fs::create_dir_all(&folder);
                    sys::shell_open(&folder, None);
                } else if clips::inside_folder(&f) {
                    sys::show_in_folder(&f);
                }
            }
            // Teste de monitor
            "winFull" => webui::set_fullscreen(msg["on"].as_bool().unwrap_or(false)),
            _ => {}
        }
    }
}

const ALL_CURSORS: [u32; 15] = [32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650, 32651, 32671];

fn part_json(p: render::Part) -> Value {
    match p {
        render::Part::Arm(i) => json!({"kind":"arm","index":i}),
        render::Part::Dot => json!({"kind":"dot"}),
        render::Part::Body => json!({"kind":"body"}),
    }
}

fn cursor_image(r: &mut Renderer, c: &Crosshair, side: u32, zoom: f32) -> Option<Pixmap> {
    let base = render::to_pixmap(r, c, 1.0, &[], 0.0)?;
    render::fit_square(&base, side, zoom)
}

/// Crosshairs the next/previous shortcuts go through: the favorites, or all of them when none is a favorite.
fn cycle_list(all: &[Crosshair]) -> Vec<String> {
    let favs: Vec<String> = all.iter().filter(|c| c.favorite).map(|c| c.id.clone()).collect();
    if favs.is_empty() {
        all.iter().map(|c| c.id.clone()).collect()
    } else {
        favs
    }
}

/// The id `step` places after `cur` in `ids`, wrapping around. From a crosshair outside the list, +1 goes to the first.
fn cycle_next(ids: &[String], cur: &str, step: i32) -> String {
    let n = ids.len() as i32;
    let next = match ids.iter().position(|i| i == cur) {
        Some(p) => (p as i32 + step).rem_euclid(n),
        None => if step > 0 { 0 } else { n - 1 },
    };
    ids[next as usize].clone()
}

/// Where the overlay window goes and where, inside it, the crosshair origin is drawn.
struct Placement {
    /// Window top-left on the screen, in physical pixels.
    x: i32,
    y: i32,
    /// Crosshair origin inside the window's bitmap.
    cx: f32,
    cy: f32,
}

/// The crosshair origin lands on the screen point (monitor left + width/2, monitor top + height/2), moved by the
/// profile offset (x right, y up). For an even monitor width that point is the boundary between the two middle
/// pixel columns, i.e. the exact geometric centre; `bias` (+0.5 for crisp odd-pixel lines) moves it onto a pixel
/// centre so such lines stay sharp. The window moves in whole pixels; the fraction of a decimal offset is drawn inside it.
fn placement(d: &Display, off_x: f32, off_y: f32, w: u32, h: u32, bias: f32) -> Placement {
    let (sx, sy) = (d.x as f32 + d.w as f32 / 2.0 + off_x, d.y as f32 + d.h as f32 / 2.0 - off_y);
    let (ix, iy) = (sx.floor(), sy.floor());
    Placement { x: ix as i32 - w as i32 / 2, y: iy as i32 - h as i32 / 2, cx: w as f32 / 2.0 + bias + (sx - ix), cy: h as f32 / 2.0 + bias + (sy - iy) }
}

fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

fn tray(ctl: HWND, add: bool) {
    // A test copy shows no tray icon: one click on it would bring a window forward.
    if sys::background() {
        return;
    }
    unsafe {
        let mut n = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: ctl,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: platform::app_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        for (d, s) in n.szTip.iter_mut().zip("Crosshair Green Dragon".encode_utf16()) {
            *d = s;
        }
        let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_DELETE }, &n);
    }
}

fn tray_menu(ctl: HWND) {
    let hidden = with(|a| a.manual_hide).unwrap_or(false);
    let en = with(|a| a.cfg.lang == "en").unwrap_or(false);
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, 1, if en { w!("Open Crosshair Green Dragon") } else { w!("Abrir Crosshair Green Dragon") });
        let toggle = match (hidden, en) {
            (true, true) => w!("Show crosshair"),
            (false, true) => w!("Hide crosshair"),
            (true, false) => w!("Mostrar mira"),
            (false, false) => w!("Ocultar mira"),
        };
        let _ = AppendMenuW(menu, MF_STRING, 2, toggle);
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 3, if en { w!("Exit") } else { w!("Sair") });
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // (the tray icon does not exist in background mode, so this only runs on a real user click)
        let _ = SetForegroundWindow(ctl);
        let choice = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, None, ctl, None);
        let _ = DestroyMenu(menu);
        match choice.0 {
            1 => webui::open(),
            2 => {
                with(|a| {
                    a.manual_hide = !a.manual_hide;
                    a.post_status();
                    a.refresh();
                });
            }
            3 => exit_app(),
            _ => {}
        }
    }
}

pub fn exit_app() {
    if let Ok(mut h) = HOST.lock() {
        h.stop();
    }
    clips::stop_all();
    let ctl = with(|a| {
        a.save();
        a.overlay.hide();
        a.ctl
    });
    webui::close();
    if let Some(ctl) = ctl {
        tray(ctl, false);
    }
    unsafe { PostQuitMessage(0) };
}

/// Seconds without a game in front before a pending update may open the window by itself.
const UPDATE_AWAY_SECS: u64 = 30;

pub fn on_window_close() {
    let minimize = with(|a| a.cfg.minimize_on_close).unwrap_or(true);
    with(|a| {
        a.editing = None;
        a.capture = None;
        a.save();
        a.refresh();
    });
    webui::close();
    // With an update pending the program does not stay in the tray: it is update or close.
    if !minimize || crate::update::pending().is_some() {
        exit_app();
    }
}

pub fn on_ui_message(text: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(text) else { return };
    match msg["cmd"].as_str() {
        // These open modal loops, so they run outside the state borrow.
        Some("pickExe") => {
            let path = platform::pick_exe(webui::hwnd());
            let tag = msg["tag"].clone();
            with(|a| a.post(json!({"ev":"pickedExe","path":path,"tag":tag})));
        }
        Some("gameAddExe") => {
            let picked = platform::pick_exe(webui::hwnd());
            let mut v = match &picked {
                Some(p) => games::add_exe(p),
                None => json!({}),
            };
            v["ev"] = json!("gameAdded");
            v["ok"] = json!(picked.is_some());
            with(|a| {
                a.refresh_known_games();
                a.post(v)
            });
        }
        Some("clipsFolder") => {
            let start = clips::config()["folder"].as_str().unwrap_or("").to_string();
            let picked = sys::pick_folder(webui::hwnd(), &start);
            let config = picked.as_ref().map(|f| clips::set_config(&json!({"folder": f})));
            let saved = match (&picked, &config) {
                (Some(f), Some(c)) => c["folder"].as_str() == Some(f.as_str()),
                _ => false,
            };
            with(|a| a.post(json!({"ev":"clipsFolderPicked","ok":saved,"config":config})));
        }
        Some("exit") => exit_app(),
        Some("minimize") | Some("winClose") => on_window_close(),
        Some("painted") => webui::painted(),
        Some("rest") => webui::unload(msg["page"].as_str().unwrap_or("library")),
        Some("winDrag") => webui::begin_drag(),
        Some("winMin") => webui::minimize(),
        Some("winMax") => webui::toggle_maximize(),
        _ => {
            with(|a| a.handle(&msg));
        }
    }
}

unsafe extern "system" fn win_event(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    with(|a| a.check_foreground());
}

unsafe extern "system" fn control_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_INPUT => {
            let events = with(|a| a.reader.read(lp)).unwrap_or_default();
            for e in events {
                with(|a| a.on_event(e));
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_ANIM => {
                    with(|a| a.tick());
                }
                TIMER_HOUSE => {
                    with(|a| a.housekeeping());
                    webui::rest_when_unused();
                    // A pending update brings the window up, but never over a game or during a recording.
                    // A window already open behind others comes to the front once, so whoever has the program running sees it.
                    thread_local!(static SHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
                    if (!webui::is_open() || !SHOWN.with(|s| s.get())) && crate::update::pending().is_some() && !clips::is_recording() && with(|a| a.away_from_games()).unwrap_or(false) {
                        SHOWN.with(|s| s.set(true));
                        webui::open();
                    }
                }
                TIMER_HUD => {
                    with(|a| a.paint_hud());
                }
                TIMER_TOAST => {
                    let more = with(|a| a.toast.as_mut().is_some_and(|t| t.tick())).unwrap_or(false);
                    if !more {
                        let _ = KillTimer(Some(h), TIMER_TOAST);
                    }
                }
                TIMER_PAD => {
                    let events = with(|a| a.reader.poll_xinput()).unwrap_or_default();
                    for e in events {
                        with(|a| a.on_event(e));
                    }
                    // 60 polls a second only while a controller is connected; otherwise one every 2 s looks for one.
                    with(|a| {
                        let fast = a.reader.pad_connected();
                        if fast != a.pad_fast {
                            a.pad_fast = fast;
                            unsafe {
                                SetTimer(Some(a.ctl), TIMER_PAD, if fast { FRAME_MS } else { PAD_IDLE_MS }, None);
                            }
                        }
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            with(|a| {
                a.displays = platform::displays();
                a.refresh();
            });
            LRESULT(0)
        }
        WM_TRAY => {
            match (lp.0 as u32) & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => webui::open(),
                WM_RBUTTONUP => tray_menu(h),
                _ => {}
            }
            LRESULT(0)
        }
        sys::WM_BUS => {
            for v in sys::drain() {
                // The new version is already starting and waits for this one to end.
                let updated = v["ev"] == "updateDone";
                with(|a| a.on_bus(v));
                if updated {
                    exit_app();
                }
            }
            LRESULT(0)
        }
        WM_HOTKEY => {
            match wp.0 as i32 {
                HK_OVERLAY => {
                    with(|a| a.toggle_hud());
                }
                // Pressed during a game, usually with this window closed: a sound says whether it worked.
                HK_CLIP_SAVE => {
                    std::thread::spawn(|| {
                        let r = clips::save_clip();
                        if !r["busy"].as_bool().unwrap_or(false) {
                            sys::chime(if r["ok"].as_bool().unwrap_or(false) { sys::Chime::Saved } else { sys::Chime::Failed });
                        }
                        sys::emit(json!({"ev":"clipSaved","r":r}));
                    });
                }
                HK_CLIP_REC => {
                    std::thread::spawn(|| {
                        let r = clips::toggle_record();
                        sys::chime(match (r["ok"].as_bool().unwrap_or(false), r["recording"].as_bool().unwrap_or(false)) {
                            (false, _) => sys::Chime::Failed,
                            (true, true) => sys::Chime::RecStart,
                            (true, false) => sys::Chime::RecStop,
                        });
                        sys::emit(json!({"ev":"clipRecorded","r":r}));
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_GAME_EVENT => {
            with(|a| a.on_game_event(wp.0));
            LRESULT(0)
        }
        WM_ACTIVATE_INSTANCE => {
            webui::open();
            LRESULT(0)
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

pub fn run() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        let hinst = platform::hinstance();
        let class = WNDCLASSW { lpfnWndProc: Some(control_proc), hInstance: hinst, lpszClassName: sys::control_class(), ..Default::default() };
        RegisterClassW(&class);
        let Ok(ctl) = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, sys::control_class(), w!("Crosshair Green Dragon Control"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None) else {
            return;
        };

        let Ok(overlay) = Overlay::new() else { return };
        migrate_old_name();
        let cfg = load_config();
        // Capture left on needs the program running after Windows starts (in the tray).
        if cfg.launch_on_startup || clips::keep_on() {
            platform::set_autostart(true);
        }
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9E37_79B9) | 1;
        let manual_hide = !cfg.visible_on_launch;
        let start_minimized = cfg.start_minimized;
        let controller = cfg.controller;

        let app = App {
            cfg,
            ctl,
            overlay,
            renderer: Renderer::default(),
            canvas: None,
            current: Crosshair::default(),
            runners: vec![],
            editing: None,
            temp: None,
            manual_hide,
            hold_hide: false,
            hold_show: false,
            saved_toggled: false,
            saved_hold: false,
            game_fg: false,
            game_hwnd: None,
            fg_exe: String::new(),
            auto_from: None,
            displays: platform::displays(),
            keys: [false; 256],
            fire_down: false,
            aim_down: false,
            mouse_on: false,
            capture: None,
            reader: input::Reader::default(),
            started: Instant::now(),
            last_tick: Instant::now(),
            anim_timer: false,
            dirty: 0,
            spin_ticks: 0,
            server: None,
            shared: Arc::new(Shared::default()),
            server_error: String::new(),
            rng: seed,
            capture_ok: false,
            hud: None,
            game_exes: vec![],
            scanned_games: vec![],
            hotkeys: json!({}),
            hk_binds: Vec::new(),
            house_ticks: 0,
            pad_fast: true,
            toast: None,
            hud_away: false,
            away_since: None,
        };
        APP.with(|a| *a.borrow_mut() = Some(app));

        sys::set_bus_window(ctl);
        input::register(ctl, controller);
        SetTimer(Some(ctl), TIMER_HOUSE, 1000, None);
        if controller {
            SetTimer(Some(ctl), TIMER_PAD, FRAME_MS, None);
        }
        let _ = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
        tray(ctl, true);
        with(|a| {
            a.sync_server();
            a.capture_ok = a.overlay.set_hidden_from_capture(a.cfg.hide_from_capture);
            if a.cfg.cursor.keep_on_start {
                a.apply_cursor(&Value::Null);
            }
            a.check_foreground();
            a.refresh();
            a.register_hotkeys();
        });
        // The crosshair is up; now the window, before anything that reads the disk or the network.
        let tray_only = std::env::args().any(|x| x == "--tray");
        if !tray_only && !start_minimized {
            webui::open();
        }
        // Known games for the clips auto start (the scan takes a few seconds).
        // After the window is up, so that reading the disk does not slow the opening.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(3));
            sys::emit(games::scan());
        });
        // Capture the user left on starts again right away (also after Windows starts).
        std::thread::spawn(|| {
            if clips::keep_on() && clips::installed() {
                std::thread::sleep(std::time::Duration::from_secs(3));
                if !clips::is_running() {
                    let r = clips::start_buffer();
                    sys::emit(json!({"ev":"clipsChanged","state":clips::state(),"r":r}));
                }
            }
        });

        crate::update::clean_up();
        crate::update::watch();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Renders like refresh() does and returns the alpha-weighted centroid of the drawn pixels in screen coordinates
    /// (pixel centres at +0.5), the window rectangle, and the bias used.
    fn on_screen(c: &Crosshair, d: &Display, scale: f32, off_x: f32, off_y: f32) -> ((f64, f64), (i32, i32, u32, u32), f32) {
        let size = scale * d.dpi as f32 / 96.0;
        let (w, h) = render::canvas_for(c, size, false);
        let bias = render::center_bias(c, size);
        let pl = placement(d, off_x, off_y, w, h, bias);
        let mut pm = Pixmap::new(w, h).unwrap();
        let mut r = Renderer::default();
        r.draw(&mut pm, c, pl.cx, pl.cy, size, &[], Global::default(), 0.0);
        let (mut sx, mut sy, mut sa) = (0f64, 0f64, 0f64);
        for (i, px) in pm.pixels().iter().enumerate() {
            let a = px.alpha() as f64;
            if a > 0.0 {
                let (x, y) = ((i as u32 % w) as f64 + 0.5, (i as u32 / w) as f64 + 0.5);
                sx += x * a;
                sy += y * a;
                sa += a;
            }
        }
        ((pl.x as f64 + sx / sa, pl.y as f64 + sy / sa), (pl.x, pl.y, w, h), bias)
    }

    fn screen(w: i32, h: i32, dpi: u32) -> Display {
        Display { id: String::new(), label: String::new(), x: 0, y: 0, w, h, dpi, primary: true }
    }

    /// A symmetric crosshair with offset 0 must be centred on the monitor's exact middle: off by 0 for crisp
    /// even-pixel lines, and by exactly +0.5 px (one pixel centre) for crisp odd-pixel lines.
    #[test]
    fn crosshair_is_centred_on_every_resolution_and_scale() {
        for (w, h) in [(1920, 1080), (2560, 1440), (3440, 1440), (1366, 768), (1080, 1920)] {
            for dpi in [96, 120, 144] {
                for c in presets().into_iter().filter(|c| c.layers.iter().all(|l| l.kind == "cross" && l.x == 0.0 && l.y == 0.0 && l.dot.x == 0.0 && l.dot.y == 0.0 && l.lines.arm_styles.is_empty() && l.lines.hidden_arms.is_empty() && l.lines.style != "tee")) {
                    let ((cx, cy), _, bias) = on_screen(&c, &screen(w, h, dpi), 1.0, 0.0, 0.0);
                    let (ex, ey) = (w as f64 / 2.0 + bias as f64, h as f64 / 2.0 + bias as f64);
                    // Anti-aliased strokes (chevrons, arcs) carry a rasterizer bias well under a tenth of a pixel.
                    let crisp = c.crisp && c.layers.iter().all(|l| matches!(l.lines.style.as_str(), "rect" | "tee"));
                    let tol = if crisp { 0.02 } else { 0.1 };
                    assert!((cx - ex).abs() < tol && (cy - ey).abs() < tol, "{} at {w}x{h} dpi {dpi}: centroid ({cx:.3},{cy:.3}) expected ({ex},{ey})", c.name);
                }
            }
        }
    }

    #[test]
    fn crosshair_cycle_goes_through_favorites_and_wraps() {
        let mut all = presets();
        let ids: Vec<String> = cycle_list(&all);
        assert_eq!(ids.len(), all.len(), "no favorites: every crosshair");
        assert_eq!(cycle_next(&ids, &ids[0], -1), ids[ids.len() - 1]);
        assert_eq!(cycle_next(&ids, &ids[ids.len() - 1], 1), ids[0]);
        all[1].favorite = true;
        all[3].favorite = true;
        let favs = cycle_list(&all);
        assert_eq!(favs, vec![all[1].id.clone(), all[3].id.clone()]);
        assert_eq!(cycle_next(&favs, &all[1].id, 1), all[3].id);
        assert_eq!(cycle_next(&favs, &all[3].id, 1), all[1].id);
        // from a crosshair that is not a favorite: forward to the first, back to the last
        assert_eq!(cycle_next(&favs, &all[0].id, 1), all[1].id);
        assert_eq!(cycle_next(&favs, &all[0].id, -1), all[3].id);
    }

    #[test]
    fn profile_offset_moves_by_exactly_that_many_pixels() {
        let c = presets().into_iter().find(|c| c.id == "dot").unwrap();
        let d = screen(3440, 1440, 96);
        let ((x0, y0), _, _) = on_screen(&c, &d, 1.0, 0.0, 0.0);
        let ((x1, y1), _, _) = on_screen(&c, &d, 1.0, -2.0, 0.0);
        assert!((x1 - x0 + 2.0).abs() < 0.02 && (y1 - y0).abs() < 0.02, "{x0},{y0} -> {x1},{y1}");
    }

    /// Diagnostic, run by hand: `cargo test --release diag_user_crosshair -- --ignored --nocapture`.
    /// Measures the user's active crosshair from their real config, as saved and with every offset zeroed.
    #[test]
    #[ignore]
    fn diag_user_crosshair() {
        let path = std::env::var("CGD_DIAG_CONFIG").map(PathBuf::from).unwrap_or_else(|_| config_path());
        let cfg: Config = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let p = cfg.profiles.iter().find(|p| p.id == cfg.active_profile).unwrap_or(&cfg.profiles[0]).clone();
        let c = cfg.crosshairs.iter().find(|c| c.id == p.crosshair_id).unwrap().clone();
        let d = screen(3440, 1440, 96);
        let report = |label: &str, c: &Crosshair, ox: f32, oy: f32| {
            let ((cx, cy), (x, y, w, h), bias) = on_screen(c, &d, p.size, ox, oy);
            println!("{label}: window rect L{x} T{y} R{} B{} ({w}x{h}), window centre ({:.1},{:.1}), bias {bias}, drawn centroid ({cx:.3},{cy:.3}), error vs (1720,720): ({:+.3},{:+.3})", x + w as i32, y + h as i32, x as f64 + w as f64 / 2.0, y as f64 + h as f64 / 2.0, cx - 1720.0, cy - 720.0);
        };
        println!("rcMonitor assumed: L0 T0 R3440 B1440, centre (1720.0,720.0); profile offset ({},{}), size {}", p.x, p.y, p.size);
        report("as saved   ", &c, p.x, p.y);
        let mut z = c.clone();
        for l in &mut z.layers {
            l.x = 0.0;
            l.y = 0.0;
            l.dot.x = 0.0;
            l.dot.y = 0.0;
        }
        report("offsets 0  ", &z, 0.0, 0.0);
        for (i, l) in c.layers.iter().enumerate() {
            let mut one = c.clone();
            one.layers.iter_mut().enumerate().for_each(|(j, m)| m.visible = j == i && l.visible);
            report(&format!("layer {i} only"), &one, p.x, p.y);
        }
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cgd-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn old_data_moves_to_the_new_folder() {
        let root = temp("move");
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("config.json"), "minhas miras").unwrap();
        assert!(migrate_dir(&old, &new).unwrap());
        assert_eq!(std::fs::read_to_string(new.join("config.json")).unwrap(), "minhas miras");
        assert!(!old.exists());
    }

    #[test]
    fn migration_never_overwrites_existing_data() {
        let root = temp("keep");
        let (old, new) = (root.join("old"), root.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("config.json"), "velho").unwrap();
        std::fs::write(new.join("config.json"), "novo").unwrap();
        assert!(!migrate_dir(&old, &new).unwrap());
        assert_eq!(std::fs::read_to_string(new.join("config.json")).unwrap(), "novo");
        assert!(old.exists());
    }

    #[test]
    fn nothing_to_migrate_is_fine() {
        let root = temp("none");
        assert!(!migrate_dir(&root.join("old"), &root.join("new")).unwrap());
    }
}