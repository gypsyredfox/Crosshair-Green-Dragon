//! Stage-based layer animation: pure timing logic, independent of the window system.
use crate::model::{Anim, Fx};

fn ease(kind: &str, p: f32) -> f32 {
    let p = p.clamp(0.0, 1.0);
    match kind {
        "easeIn" => p * p * p,
        "easeOut" => 1.0 - (1.0 - p).powi(3),
        "bounce" => {
            let (n, d) = (7.5625, 2.75);
            if p < 1.0 / d {
                n * p * p
            } else if p < 2.0 / d {
                let q = p - 1.5 / d;
                n * q * q + 0.75
            } else if p < 2.5 / d {
                let q = p - 2.25 / d;
                n * q * q + 0.9375
            } else {
                let q = p - 2.625 / d;
                n * q * q + 0.984375
            }
        }
        "elastic" => {
            if p == 0.0 || p == 1.0 {
                p
            } else {
                let c = std::f32::consts::TAU / 3.0;
                2f32.powf(-10.0 * p) * ((p * 10.0 - 0.75) * c).sin() + 1.0
            }
        }
        _ => p,
    }
}

/// Accumulated effect at one instant. Colors carry (target, progress) from the last stage touching them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    pub fx: Fx,
    pub line_mix: f32,
    pub dot_mix: f32,
    pub outline_mix: f32,
}

fn add(out: &mut Applied, f: &Fx, p: f32) {
    let t = &mut out.fx;
    t.dx += f.dx * p;
    t.dy += f.dy * p;
    t.scale += f.scale * p;
    t.rotation += f.rotation * p;
    t.opacity += f.opacity * p;
    t.gap += f.gap * p;
    t.length += f.length * p;
    t.thickness += f.thickness * p;
    t.dot += f.dot * p;
    t.outline += f.outline * p;
    t.blur += f.blur * p;
    if f.line_color.is_some() {
        t.line_color = f.line_color.clone();
        out.line_mix = p;
    }
    if f.dot_color.is_some() {
        t.dot_color = f.dot_color.clone();
        out.dot_mix = p;
    }
    if f.outline_color.is_some() {
        t.outline_color = f.outline_color.clone();
        out.outline_mix = p;
    }
}

pub fn total_ms(a: &Anim) -> f32 {
    a.stages.iter().map(|s| (s.delay + s.duration) as f32).sum()
}

pub fn evaluate(a: &Anim, t: f32) -> Applied {
    let mut out = Applied::default();
    let mut start = 0.0;
    for s in &a.stages {
        let begin = start + s.delay as f32;
        let end = begin + s.duration as f32;
        if t >= end {
            add(&mut out, &s.fx, 1.0);
        } else if t > begin {
            add(&mut out, &s.fx, ease(&s.easing, (t - begin) / s.duration.max(1) as f32));
            break;
        } else {
            break;
        }
        start = end;
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Runner {
    pub t: f32,
    pub dir: f32,
    pub playing: bool,
}
impl Default for Runner {
    fn default() -> Self {
        Self { t: 0.0, dir: 1.0, playing: false }
    }
}

impl Runner {
    pub fn press(&mut self, a: &Anim) {
        self.dir = 1.0;
        if a.activation == "press" {
            self.t = 0.0;
            self.playing = true;
            return;
        }
        match a.release.as_str() {
            "pause" => self.playing = self.t < total_ms(a),
            "reverse" => self.playing = true,
            _ => {
                self.t = 0.0;
                self.playing = true;
            }
        }
    }

    pub fn release(&mut self, a: &Anim) {
        if a.activation == "press" {
            return;
        }
        match a.release.as_str() {
            "pause" => self.playing = false,
            "reverse" => {
                self.dir = -1.0;
                self.playing = true;
            }
            _ => {
                self.t = 0.0;
                self.playing = false;
            }
        }
    }

    /// The reload key rewinds animations that hold their position on release.
    pub fn reload(&mut self, a: &Anim) {
        if a.release == "pause" {
            *self = Self::default();
        }
    }

    pub fn tick(&mut self, a: &Anim, dt: f32) {
        if !self.playing {
            return;
        }
        let total = total_ms(a);
        if total <= 0.0 {
            self.playing = false;
            return;
        }
        self.t += dt * self.dir;
        if self.dir > 0.0 && self.t >= total {
            if a.alternate {
                self.t = total;
                self.dir = -1.0;
            } else if a.looped {
                self.t %= total;
            } else {
                self.t = total;
                self.playing = false;
            }
        } else if self.dir < 0.0 && self.t <= 0.0 {
            self.t = 0.0;
            self.dir = 1.0;
            self.playing = a.looped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Stage;

    fn anim(release: &str, activation: &str) -> Anim {
        Anim {
            enabled: true,
            release: release.into(),
            activation: activation.into(),
            stages: vec![
                Stage { duration: 100, easing: "linear".into(), fx: Fx { gap: 10.0, ..Default::default() }, ..Default::default() },
                Stage { delay: 50, duration: 100, easing: "linear".into(), fx: Fx { gap: 5.0, ..Default::default() }, ..Default::default() },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn stages_accumulate_in_sequence_with_delay() {
        let a = anim("reset", "hold");
        assert_eq!(total_ms(&a), 250.0);
        assert_eq!(evaluate(&a, 50.0).fx.gap, 5.0);
        assert_eq!(evaluate(&a, 120.0).fx.gap, 10.0);
        assert_eq!(evaluate(&a, 200.0).fx.gap, 12.5);
        assert_eq!(evaluate(&a, 999.0).fx.gap, 15.0);
    }

    #[test]
    fn easings_hit_their_endpoints() {
        for k in ["linear", "easeIn", "easeOut", "bounce", "elastic"] {
            assert!(ease(k, 0.0).abs() < 1e-4, "{k}");
            assert!((ease(k, 1.0) - 1.0).abs() < 1e-4, "{k}");
        }
    }

    #[test]
    fn release_behaviors() {
        let a = anim("reset", "hold");
        let mut r = Runner::default();
        r.press(&a);
        r.tick(&a, 60.0);
        r.release(&a);
        assert_eq!((r.t, r.playing), (0.0, false));

        let a = anim("pause", "hold");
        let mut r = Runner::default();
        r.press(&a);
        r.tick(&a, 60.0);
        r.release(&a);
        assert_eq!((r.t, r.playing), (60.0, false));
        r.reload(&a);
        assert_eq!(r.t, 0.0);

        let a = anim("reverse", "hold");
        let mut r = Runner::default();
        r.press(&a);
        r.tick(&a, 60.0);
        r.release(&a);
        r.tick(&a, 100.0);
        assert_eq!((r.t, r.playing), (0.0, false));
    }

    #[test]
    fn press_plays_through_release_and_restarts() {
        let a = anim("reset", "press");
        let mut r = Runner::default();
        r.press(&a);
        r.tick(&a, 60.0);
        r.release(&a);
        assert!(r.playing);
        r.tick(&a, 500.0);
        assert_eq!((r.t, r.playing), (250.0, false));
        r.press(&a);
        assert_eq!((r.t, r.playing), (0.0, true));
    }

    #[test]
    fn loop_and_alternate_keep_running() {
        let mut a = anim("reset", "hold");
        a.looped = true;
        a.alternate = true;
        let mut r = Runner::default();
        r.press(&a);
        r.tick(&a, 300.0);
        assert_eq!(r.dir, -1.0);
        r.tick(&a, 300.0);
        assert!(r.playing);
        assert_eq!(r.dir, 1.0);
    }
}
