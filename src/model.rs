//! Data model and persisted configuration. The format is specific to Crosshair Green Dragon.
use serde::{Deserialize, Serialize};

/// Changes to one arm. Empty fields follow the layer's line settings.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ArmStyle {
    pub index: u32,
    pub length: Option<f32>,
    pub thickness: Option<f32>,
    pub gap: Option<f32>,
    pub color: Option<String>,
    pub alpha: Option<f32>,
    pub blur: Option<f32>,
    pub rotation: f32,
    pub x: f32,
    /// Positive values move the arm up.
    pub y: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Lines {
    pub enabled: bool,
    /// rect | triangle | chevronIn | chevronOut | arc | tee
    pub style: String,
    pub arms: u32,
    /// Indexes of arms switched off individually.
    pub hidden_arms: Vec<u32>,
    pub arm_styles: Vec<ArmStyle>,
    pub color: String,
    pub alpha: f32,
    pub length: f32,
    pub thickness: f32,
    pub gap: f32,
    pub rotation: f32,
    pub blur: f32,
}
impl Default for Lines {
    fn default() -> Self {
        Self {
            enabled: true,
            style: "rect".into(),
            arms: 4,
            hidden_arms: vec![],
            arm_styles: vec![],
            color: "#00FF7F".into(),
            alpha: 1.0,
            length: 6.0,
            thickness: 2.0,
            gap: 3.0,
            rotation: 0.0,
            blur: 0.0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Dot {
    pub enabled: bool,
    /// circle | square | diamond
    pub style: String,
    pub color: String,
    pub alpha: f32,
    pub diameter: f32,
    pub blur: f32,
    pub x: f32,
    /// Positive values move the dot up.
    pub y: f32,
}
impl Default for Dot {
    fn default() -> Self {
        Self { enabled: false, style: "circle".into(), color: "#00FF7F".into(), alpha: 1.0, diameter: 2.0, blur: 0.0, x: 0.0, y: 0.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Outline {
    pub enabled: bool,
    pub color: String,
    pub alpha: f32,
    pub thickness: f32,
    pub blur: f32,
}
impl Default for Outline {
    fn default() -> Self {
        Self { enabled: true, color: "#000000".into(), alpha: 0.85, thickness: 1.0, blur: 0.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Shape {
    /// circle | square | triangle | diamond
    pub form: String,
    pub width: f32,
    pub height: f32,
    pub filled: bool,
    pub stroke: f32,
    pub color: String,
    pub alpha: f32,
}
impl Default for Shape {
    fn default() -> Self {
        Self { form: "circle".into(), width: 20.0, height: 20.0, filled: false, stroke: 2.0, color: "#00FF7F".into(), alpha: 1.0 }
    }
}

/// Raster content. Text and imported images are converted to PNG frames by the interface.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ImageData {
    pub frames: Vec<String>,
    pub delays: Vec<u32>,
    pub width: f32,
    pub height: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct TextData {
    pub content: String,
    pub font: String,
    pub size: f32,
    pub color: String,
}
impl Default for TextData {
    fn default() -> Self {
        Self { content: String::new(), font: "Segoe UI".into(), size: 18.0, color: "#FFFFFF".into() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Stroke {
    pub points: Vec<[f32; 2]>,
    pub width: f32,
    pub color: String,
    pub alpha: f32,
}
impl Default for Stroke {
    fn default() -> Self {
        Self { points: vec![], width: 2.0, color: "#00FF7F".into(), alpha: 1.0 }
    }
}

/// Additive changes a stage applies on top of the layer's base values.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Fx {
    pub dx: f32,
    pub dy: f32,
    pub scale: f32,
    pub rotation: f32,
    pub opacity: f32,
    pub gap: f32,
    pub length: f32,
    pub thickness: f32,
    pub dot: f32,
    pub outline: f32,
    pub blur: f32,
    pub line_color: Option<String>,
    pub dot_color: Option<String>,
    pub outline_color: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Stage {
    pub delay: u32,
    pub duration: u32,
    /// linear | easeIn | easeOut | bounce | elastic
    pub easing: String,
    pub fx: Fx,
}
impl Default for Stage {
    fn default() -> Self {
        Self { delay: 0, duration: 120, easing: "easeOut".into(), fx: Fx::default() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Anim {
    pub enabled: bool,
    /// Turned off by the user: no animation plays, whatever the other settings say.
    pub disabled: bool,
    /// fire | aim | auto
    pub trigger: String,
    /// hold | press
    pub activation: String,
    /// reset | pause | reverse
    pub release: String,
    pub looped: bool,
    pub alternate: bool,
    pub stages: Vec<Stage>,
}
impl Anim {
    pub fn on(&self) -> bool {
        self.enabled && !self.disabled
    }
}
impl Default for Anim {
    fn default() -> Self {
        Self {
            enabled: false,
            disabled: false,
            trigger: "fire".into(),
            activation: "hold".into(),
            release: "reverse".into(),
            looped: false,
            alternate: false,
            stages: vec![],
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Layer {
    pub id: String,
    pub name: String,
    pub visible: bool,
    /// cross | shape | image | text | path
    pub kind: String,
    pub x: f32,
    /// Positive values move the layer up.
    pub y: f32,
    pub scale: f32,
    pub rotation: f32,
    pub opacity: f32,
    pub lines: Lines,
    pub dot: Dot,
    pub outline: Outline,
    pub shape: Shape,
    pub image: ImageData,
    pub text: TextData,
    pub strokes: Vec<Stroke>,
    pub anim: Anim,
}
impl Default for Layer {
    fn default() -> Self {
        Self {
            id: "l1".into(),
            name: "Camada".into(),
            visible: true,
            kind: "cross".into(),
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            rotation: 0.0,
            opacity: 1.0,
            lines: Lines::default(),
            dot: Dot::default(),
            outline: Outline::default(),
            shape: Shape::default(),
            image: ImageData::default(),
            text: TextData::default(),
            strokes: vec![],
            anim: Anim::default(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Crosshair {
    pub id: String,
    pub name: String,
    pub crisp: bool,
    pub favorite: bool,
    pub bind: Bind,
    pub layers: Vec<Layer>,
}

/// mods bitmask: 1 ctrl, 2 shift, 4 alt. key: Windows virtual key (mouse buttons use VK 1, 2, 4, 5, 6). 0 is unbound.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Bind {
    pub mods: u8,
    pub key: u32,
    pub pad: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub exes: Vec<String>,
    pub crosshair_id: String,
    pub size: f32,
    pub x: f32,
    pub y: f32,
}
impl Default for Profile {
    fn default() -> Self {
        Self { id: "default".into(), name: "Padrão".into(), exes: vec![], crosshair_id: "classic".into(), size: 1.0, x: 0.0, y: 0.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct SavedPosition {
    pub name: String,
    pub x: f32,
    pub y: f32,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct RecentGame {
    pub name: String,
    pub exe_path: String,
    pub last_seen: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Binds {
    pub toggle: Bind,
    pub aim: Bind,
    pub fire: Bind,
    pub reload: Bind,
    pub spin: Bind,
    /// Next / previous crosshair among the favorites (all of them when none is a favorite).
    pub next: Bind,
    pub prev: Bind,
    /// none | toggle | hideHold | showHold | toggleSaved | showSavedHold
    pub aim_action: String,
    pub aim_saved_id: String,
    pub toggle_enabled: bool,
}
impl Default for Binds {
    fn default() -> Self {
        Self {
            toggle: Bind { mods: 6, key: 0x5A, pad: String::new() },
            aim: Bind { mods: 0, key: 2, pad: "LT".into() },
            fire: Bind { mods: 0, key: 1, pad: "RT".into() },
            reload: Bind { mods: 0, key: 0x52, pad: "X".into() },
            spin: Bind::default(),
            next: Bind::default(),
            prev: Bind::default(),
            aim_action: "none".into(),
            aim_saved_id: String::new(),
            toggle_enabled: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Randomizer {
    pub use_saved: bool,
    pub use_generated: bool,
    pub auto_spin: bool,
    pub auto_seconds: u32,
    pub sounds: bool,
    pub spin_seconds: f32,
    pub m_spin: bool,
    pub m_flicker: bool,
    pub m_big: bool,
    pub m_rainbow: bool,
}
impl Default for Randomizer {
    fn default() -> Self {
        Self {
            use_saved: true,
            use_generated: true,
            auto_spin: false,
            auto_seconds: 30,
            sounds: true,
            spin_seconds: 2.0,
            m_spin: false,
            m_flicker: false,
            m_big: false,
            m_rainbow: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Integrations {
    pub streamer_enabled: bool,
    pub streamer_port: u16,
    pub cs2_enabled: bool,
    pub cs2_token: String,
    pub cs2_on_kill: bool,
    pub cs2_on_death: bool,
    pub cs2_on_round: bool,
}
impl Default for Integrations {
    fn default() -> Self {
        Self {
            streamer_enabled: false,
            streamer_port: 47821,
            cs2_enabled: false,
            cs2_token: String::new(),
            cs2_on_kill: true,
            cs2_on_death: false,
            cs2_on_round: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct CursorCfg {
    pub keep_on_start: bool,
    pub types: Vec<u32>,
    pub crosshair_id: String,
    pub size: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// Enlarges the content inside the cursor frame; higher values crop the edges.
    pub zoom: f32,
}
impl Default for CursorCfg {
    fn default() -> Self {
        Self { keep_on_start: false, types: vec![], crosshair_id: String::new(), size: 32, hot_x: 16, hot_y: 16, zoom: 1.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub lang: String,
    pub theme: String,
    pub ui_sounds: bool,
    pub display: String,
    pub only_in_game: bool,
    pub visible_on_launch: bool,
    pub launch_on_startup: bool,
    pub start_minimized: bool,
    pub minimize_on_close: bool,
    pub animations: bool,
    pub limit_size: bool,
    pub ignore_dpi: bool,
    /// Keeps the overlay out of screenshots, recordings and screen sharing.
    pub hide_from_capture: bool,
    pub controller: bool,
    pub profile_detection: bool,
    /// off | arrows | wasd
    pub move_shortcut: String,
    pub size_shortcut: bool,
    pub tutorial_done: bool,
    pub binds: Binds,
    pub randomizer: Randomizer,
    pub integrations: Integrations,
    pub cursor: CursorCfg,
    pub crosshairs: Vec<Crosshair>,
    pub profiles: Vec<Profile>,
    pub active_profile: String,
    pub positions: Vec<SavedPosition>,
    pub custom_games: Vec<String>,
    pub recent_games: Vec<RecentGame>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            lang: "pt".into(),
            theme: "dark".into(),
            ui_sounds: false,
            display: String::new(),
            only_in_game: false,
            visible_on_launch: true,
            launch_on_startup: false,
            start_minimized: false,
            minimize_on_close: true,
            animations: true,
            limit_size: true,
            ignore_dpi: false,
            hide_from_capture: false,
            controller: false,
            profile_detection: true,
            move_shortcut: "off".into(),
            size_shortcut: false,
            tutorial_done: false,
            binds: Binds::default(),
            randomizer: Randomizer::default(),
            integrations: Integrations::default(),
            cursor: CursorCfg::default(),
            crosshairs: presets(),
            profiles: vec![Profile::default()],
            active_profile: "default".into(),
            positions: vec![],
            custom_games: vec![],
            recent_games: vec![],
        }
    }
}

fn cross(id: &str, name: &str, f: impl FnOnce(&mut Layer)) -> Crosshair {
    let mut layer = Layer::default();
    f(&mut layer);
    Crosshair { id: id.into(), name: name.into(), crisp: true, layers: vec![layer], ..Default::default() }
}

/// Starter designs created for this program.
pub fn presets() -> Vec<Crosshair> {
    vec![
        cross("classic", "Clássica", |_| {}),
        cross("dot", "Ponto", |l| {
            l.lines.enabled = false;
            l.dot.enabled = true;
            l.dot.diameter = 4.0;
        }),
        cross("ring", "Anel", |l| {
            l.kind = "shape".into();
            l.shape.width = 18.0;
            l.shape.height = 18.0;
            l.dot.enabled = true;
        }),
        cross("tee", "T tático", |l| {
            l.lines.style = "tee".into();
            l.lines.length = 8.0;
            l.dot.enabled = true;
            l.dot.diameter = 2.0;
        }),
        cross("chevron", "Chevron", |l| {
            l.lines.style = "chevronIn".into();
            l.lines.arms = 3;
            l.lines.length = 9.0;
            l.lines.gap = 6.0;
            l.lines.color = "#FFD166".into();
        }),
        cross("arcs", "Arcos", |l| {
            l.lines.style = "arc".into();
            l.lines.length = 18.0;
            l.lines.gap = 14.0;
            l.lines.color = "#4CC9F0".into();
            l.dot.enabled = true;
            l.dot.color = "#4CC9F0".into();
        }),
        cross("spread", "Abertura ao atirar", |l| {
            l.lines.color = "#FF5D73".into();
            l.anim.enabled = true;
            l.anim.stages = vec![Stage { duration: 80, fx: Fx { gap: 7.0, ..Default::default() }, ..Default::default() }];
        }),
        cross("pulse", "Pulso", |l| {
            l.lines.enabled = false;
            l.dot.enabled = true;
            l.dot.diameter = 5.0;
            l.dot.color = "#C77DFF".into();
            l.anim.enabled = true;
            l.anim.trigger = "auto".into();
            l.anim.looped = true;
            l.anim.alternate = true;
            l.anim.stages = vec![Stage { duration: 500, easing: "easeIn".into(), fx: Fx { dot: 3.0, opacity: -0.4, ..Default::default() }, ..Default::default() }];
        }),
    ]
}

/// Applies an RFC 7386-style merge patch; arrays and scalars replace.
pub fn merge(target: &mut serde_json::Value, patch: &serde_json::Value) {
    use serde_json::Value::Object;
    match (target, patch) {
        (Object(t), Object(p)) => {
            for (k, v) in p {
                merge(t.entry(k.clone()).or_insert(serde_json::Value::Null), v);
            }
        }
        (t, p) => *t = p.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_and_tolerates_missing_fields() {
        let cfg = Config::default();
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<Config>(&json).unwrap(), cfg);
        let partial: Config = serde_json::from_str(r#"{"lang":"en"}"#).unwrap();
        assert_eq!(partial.lang, "en");
        assert_eq!(partial.binds.fire.key, 1);
    }

    #[test]
    fn older_configs_with_integer_positions_still_load() {
        let old: Config = serde_json::from_str(r#"{"profiles":[{"id":"default","x":100,"y":-5,"size":1}],"positions":[{"name":"a","x":3,"y":4}],"cursor":{"size":48}}"#).unwrap();
        assert_eq!(old.profiles[0].x, 100.0);
        assert_eq!(old.positions[0].y, 4.0);
        assert_eq!(old.cursor.size, 48);
        assert_eq!(old.cursor.zoom, 1.0);
    }

    #[test]
    fn capture_hiding_defaults_off() {
        let old: Config = serde_json::from_str(r#"{"lang":"pt","ignoreDpi":false}"#).unwrap();
        assert!(!old.hide_from_capture);
        let off: Config = serde_json::from_str(r#"{"hideFromCapture":false}"#).unwrap();
        assert!(!off.hide_from_capture);
    }

    #[test]
    fn decimal_positions_round_trip() {
        let mut cfg = Config::default();
        cfg.profiles[0].x = 12.5;
        cfg.crosshairs[0].layers[0].lines.gap = 0.1;
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.profiles[0].x, 12.5);
        assert_eq!(back.crosshairs[0].layers[0].lines.gap, 0.1);
    }

    #[test]
    fn merge_replaces_arrays_and_keeps_siblings() {
        let mut v = serde_json::to_value(Config::default()).unwrap();
        merge(&mut v, &serde_json::json!({"binds":{"aimAction":"toggle"},"positions":[{"name":"a","x":1,"y":2}]}));
        let cfg: Config = serde_json::from_value(v).unwrap();
        assert_eq!(cfg.binds.aim_action, "toggle");
        assert_eq!(cfg.binds.fire.key, 1);
        assert_eq!(cfg.positions.len(), 1);
    }
}

#[cfg(test)]
mod anim_switch_tests {
    use super::Anim;

    #[test]
    fn disabled_overrides_enabled() {
        let mut a = Anim { enabled: true, ..Default::default() };
        assert!(a.on());
        a.disabled = true;
        assert!(!a.on());
        let back: Anim = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert!(back.disabled && !back.on());
        let old: Anim = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(!old.disabled && old.on());
    }
}
