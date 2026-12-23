//! Software crosshair renderer and SVG exporter. Every layer is reduced to primitive polygons,
//! so the overlay, the editor preview, the stream page and exports all draw the same geometry.
use crate::anim::Applied;
use crate::model::{Crosshair, Layer};
use base64::Engine;
use std::collections::HashMap;
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba(pub f32, pub f32, pub f32, pub f32);

pub fn parse_color(s: &str, alpha: f32) -> Rgba {
    let h = s.trim_start_matches('#');
    let c = |i: usize| h.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok()).unwrap_or(255) as f32 / 255.0;
    Rgba(c(0), c(2), c(4), alpha.clamp(0.0, 1.0))
}

fn mix(a: Rgba, target: Option<&String>, p: f32) -> Rgba {
    match target {
        Some(s) => {
            let b = parse_color(s, a.3);
            Rgba(a.0 + (b.0 - a.0) * p, a.1 + (b.1 - a.1) * p, a.2 + (b.2 - a.2) * p, a.3)
        }
        None => a,
    }
}

fn hue_shift(c: Rgba, deg: f32) -> Rgba {
    let (s, co) = deg.to_radians().sin_cos();
    let m = |a: f32, b: f32, d: f32| (a * c.0 + b * c.1 + d * c.2).clamp(0.0, 1.0);
    Rgba(
        m(0.299 + 0.701 * co + 0.168 * s, 0.587 - 0.587 * co + 0.330 * s, 0.114 - 0.114 * co - 0.497 * s),
        m(0.299 - 0.299 * co - 0.328 * s, 0.587 + 0.413 * co + 0.035 * s, 0.114 - 0.114 * co + 0.292 * s),
        m(0.299 - 0.3 * co + 1.25 * s, 0.587 - 0.588 * co - 1.05 * s, 0.114 + 0.886 * co - 0.203 * s),
        c.3,
    )
}

#[derive(Clone, Debug)]
pub struct Prim {
    pub pts: Vec<[f32; 2]>,
    pub closed: bool,
    /// None fills the polygon; Some(w) strokes it.
    pub stroke: Option<f32>,
    pub color: Rgba,
    pub outline: Option<(f32, Rgba, f32)>,
    pub blur: f32,
    /// Axis-aligned bar in crisp mode: drawn without anti-aliasing.
    pub bar: bool,
    pub part: Part,
}

/// Which piece of a layer a primitive belongs to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Arm(u32),
    Dot,
    Body,
}

fn rotate(p: [f32; 2], deg: f32) -> [f32; 2] {
    let (s, c) = deg.to_radians().sin_cos();
    [p[0] * c - p[1] * s, p[0] * s + p[1] * c]
}

fn circle(cx: f32, cy: f32, rx: f32, ry: f32) -> Vec<[f32; 2]> {
    (0..64)
        .map(|i| {
            let a = i as f32 / 64.0 * std::f32::consts::TAU;
            [cx + rx * a.cos(), cy + ry * a.sin()]
        })
        .collect()
}

struct Resolved<'a> {
    l: &'a Layer,
    fx: Applied,
}

fn build(r: &Resolved) -> Vec<Prim> {
    let l = r.l;
    let f = &r.fx.fx;
    let op = (l.opacity + f.opacity).clamp(0.0, 1.0);
    let mut out = Vec::new();
    let o_thick = (l.outline.thickness + f.outline).max(0.0);
    let outline = (l.outline.enabled && o_thick > 0.0).then(|| {
        let c = parse_color(&l.outline.color, l.outline.alpha * op);
        (o_thick, mix(c, f.outline_color.as_ref(), r.fx.outline_mix), l.outline.blur.max(0.0))
    });

    match l.kind.as_str() {
        "cross" => {
            if l.lines.enabled {
                let tee = l.lines.style == "tee";
                let arms = if tee { 4 } else { l.lines.arms.clamp(1, 16) };
                {
                    for i in 0..arms {
                        if (tee && i == 0) || l.lines.hidden_arms.contains(&i) {
                            continue;
                        }
                        let st = l.lines.arm_styles.iter().find(|s| s.index == i);
                        let len = (st.and_then(|s| s.length).unwrap_or(l.lines.length) + f.length).max(0.0);
                        let th = (st.and_then(|s| s.thickness).unwrap_or(l.lines.thickness) + f.thickness).max(0.0);
                        let gap = st.and_then(|s| s.gap).unwrap_or(l.lines.gap) + f.gap;
                        if len <= 0.0 || th <= 0.0 {
                            continue;
                        }
                        let blur = (st.and_then(|s| s.blur).unwrap_or(l.lines.blur) + f.blur).max(0.0);
                        let base = st.and_then(|s| s.color.as_deref()).unwrap_or(&l.lines.color);
                        let alpha = st.and_then(|s| s.alpha).unwrap_or(l.lines.alpha);
                        let color = mix(parse_color(base, alpha * op), f.line_color.as_ref(), r.fx.line_mix);
                        let ang = l.lines.rotation + 360.0 / arms as f32 * i as f32 + st.map_or(0.0, |s| s.rotation);
                        let (ox, oy) = st.map_or((0.0, 0.0), |s| (s.x, -s.y));
                        let (pts, closed, stroke): (Vec<[f32; 2]>, bool, Option<f32>) = match l.lines.style.as_str() {
                            "triangle" => (vec![[0.0, -gap], [th / 2.0, -gap - len], [-th / 2.0, -gap - len]], true, None),
                            "chevronIn" => (vec![[-len / 2.0, -gap - len / 2.0], [0.0, -gap], [len / 2.0, -gap - len / 2.0]], false, Some(th)),
                            "chevronOut" => (vec![[-len / 2.0, -gap], [0.0, -gap - len / 2.0], [len / 2.0, -gap]], false, Some(th)),
                            "arc" => {
                                let radius = gap.max(1.0);
                                let sweep = (len / radius).min(std::f32::consts::TAU);
                                let n = 24;
                                let pts = (0..=n)
                                    .map(|k| {
                                        let a = -std::f32::consts::FRAC_PI_2 - sweep / 2.0 + sweep * k as f32 / n as f32;
                                        [radius * a.cos(), radius * a.sin()]
                                    })
                                    .collect();
                                (pts, false, Some(th))
                            }
                            _ => (vec![[-th / 2.0, -gap - len], [th / 2.0, -gap - len], [th / 2.0, -gap], [-th / 2.0, -gap]], true, None),
                        };
                        let rect = matches!(l.lines.style.as_str(), "rect" | "tee");
                        let placed = pts.iter().map(|p| rotate(*p, ang)).map(|p| [p[0] + ox, p[1] + oy]).collect();
                        out.push(Prim { pts: placed, closed, stroke, color, outline, blur, bar: rect && (ang.rem_euclid(90.0) == 0.0), part: Part::Arm(i) });
                    }
                }
            }
            if l.dot.enabled {
                let d = (l.dot.diameter + f.dot).max(0.0);
                if d > 0.0 {
                    let color = mix(parse_color(&l.dot.color, l.dot.alpha * op), f.dot_color.as_ref(), r.fx.dot_mix);
                    let h = d / 2.0;
                    let (pts, bar) = match l.dot.style.as_str() {
                        "square" => (vec![[-h, -h], [h, -h], [h, h], [-h, h]], true),
                        "diamond" => (vec![[0.0, -h], [h, 0.0], [0.0, h], [-h, 0.0]], false),
                        _ => (circle(0.0, 0.0, h, h), false),
                    };
                    let pts = pts.iter().map(|p: &[f32; 2]| [p[0] + l.dot.x, p[1] - l.dot.y]).collect();
                    out.push(Prim { pts, closed: true, stroke: None, color, outline, blur: (l.dot.blur + f.blur).max(0.0), bar, part: Part::Dot });
                }
            }
        }
        "shape" => {
            let s = &l.shape;
            let color = mix(parse_color(&s.color, s.alpha * op), f.line_color.as_ref(), r.fx.line_mix);
            let (w, h) = (s.width / 2.0, s.height / 2.0);
            let pts = match s.form.as_str() {
                "square" => vec![[-w, -h], [w, -h], [w, h], [-w, h]],
                "triangle" => vec![[0.0, -h], [w, h], [-w, h]],
                "diamond" => vec![[0.0, -h], [w, 0.0], [0.0, h], [-w, 0.0]],
                _ => circle(0.0, 0.0, w, h),
            };
            let stroke = (!s.filled).then_some((s.stroke + f.thickness).max(0.1));
            out.push(Prim { pts, closed: true, stroke, color, outline, blur: f.blur.max(0.0), bar: false, part: Part::Body });
            if l.dot.enabled {
                let d = (l.dot.diameter + f.dot).max(0.0);
                let color = mix(parse_color(&l.dot.color, l.dot.alpha * op), f.dot_color.as_ref(), r.fx.dot_mix);
                out.push(Prim { pts: circle(l.dot.x, -l.dot.y, d / 2.0, d / 2.0), closed: true, stroke: None, color, outline, blur: 0.0, bar: false, part: Part::Dot });
            }
        }
        "path" => {
            for s in &l.strokes {
                if s.points.len() >= 2 {
                    let color = mix(parse_color(&s.color, s.alpha * op), f.line_color.as_ref(), r.fx.line_mix);
                    out.push(Prim { pts: s.points.clone(), closed: false, stroke: Some((s.width + f.thickness).max(0.1)), color, outline, blur: f.blur.max(0.0), bar: false, part: Part::Body });
                }
            }
        }
        _ => {}
    }
    out
}

fn to_path(p: &Prim) -> Option<tiny_skia::Path> {
    let mut b = PathBuilder::new();
    let first = p.pts.first()?;
    b.move_to(first[0], first[1]);
    for q in &p.pts[1..] {
        b.line_to(q[0], q[1]);
    }
    if p.closed {
        b.close();
    }
    b.finish()
}

/// Aliasing is only safe on whole pixels: a fractional size must stay anti-aliased or it would snap and look ignored.
fn pixel_aligned(p: &Prim, ts: Transform) -> bool {
    let near = |v: f32| (v - v.round()).abs() < 0.01;
    p.pts.iter().all(|q| near(ts.sx * q[0] + ts.kx * q[1] + ts.tx) && near(ts.ky * q[0] + ts.sy * q[1] + ts.ty))
}

fn paint(c: Rgba, aa: bool) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(tiny_skia::Color::from_rgba(c.0, c.1, c.2, c.3).unwrap_or(tiny_skia::Color::WHITE));
    p.anti_alias = aa;
    p
}

fn box_blur(pm: &mut Pixmap, sigma: f32) {
    let radius = sigma.ceil() as i32;
    if radius <= 0 {
        return;
    }
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let data = pm.data_mut();
    let mut tmp = vec![0u8; data.len()];
    let window = (radius * 2 + 1) as u32;
    let pass = |src: &[u8], dst: &mut [u8], horizontal: bool| {
        let (major, minor) = if horizontal { (h, w) } else { (w, h) };
        for a in 0..major {
            let idx = |b: i32| {
                let b = b.clamp(0, minor - 1);
                (if horizontal { (a * w + b) * 4 } else { (b * w + a) * 4 }) as usize
            };
            let mut sum = [0u32; 4];
            for b in -radius..=radius {
                let i = idx(b);
                for c in 0..4 {
                    sum[c] += src[i + c] as u32;
                }
            }
            for b in 0..minor {
                let i = idx(b);
                for c in 0..4 {
                    dst[i + c] = (sum[c] / window) as u8;
                }
                let (add, sub) = (idx(b + radius + 1), idx(b - radius));
                for c in 0..4 {
                    sum[c] = sum[c] + src[add + c] as u32 - src[sub + c] as u32;
                }
            }
        }
    };
    for _ in 0..2 {
        pass(&*data, &mut tmp, true);
        pass(&tmp, data, false);
    }
}

fn draw_shape(pm: &mut Pixmap, path: &tiny_skia::Path, stroke: Option<f32>, closed: bool, color: Rgba, ts: Transform, aa: bool) {
    match stroke {
        None => {
            pm.fill_path(path, &paint(color, aa), FillRule::Winding, ts, None);
        }
        Some(width) => {
            let st = Stroke { width, line_cap: if closed { LineCap::Butt } else { LineCap::Round }, line_join: LineJoin::Round, ..Default::default() };
            pm.stroke_path(path, &paint(color, aa), &st, ts, None);
        }
    }
}

fn draw_blurred(target: &mut Pixmap, blur_px: f32, draw: impl FnOnce(&mut Pixmap)) {
    if blur_px <= 0.25 {
        draw(target);
        return;
    }
    if let Some(mut tmp) = Pixmap::new(target.width(), target.height()) {
        draw(&mut tmp);
        box_blur(&mut tmp, blur_px);
        target.draw_pixmap(0, 0, tmp.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
}

/// Whole-crosshair effects from the randomizer modifiers.
#[derive(Clone, Copy, Debug)]
pub struct Global {
    pub rotation: f32,
    pub alpha: f32,
    pub scale: f32,
    pub hue: f32,
}
impl Default for Global {
    fn default() -> Self {
        Self { rotation: 0.0, alpha: 1.0, scale: 1.0, hue: 0.0 }
    }
}

#[derive(Default)]
pub struct Renderer {
    images: HashMap<(String, usize, usize), Option<Pixmap>>,
}

impl Renderer {
    pub fn clear_cache(&mut self) {
        self.images.clear();
    }

    fn frame(&mut self, l: &Layer, i: usize) -> Option<&Pixmap> {
        let data = l.image.frames.get(i)?;
        let key = (l.id.clone(), i, data.len());
        self.images
            .entry(key)
            .or_insert_with(|| base64::engine::general_purpose::STANDARD.decode(data).ok().and_then(|b| Pixmap::decode_png(&b).ok()))
            .as_ref()
    }

    /// Draws into `pm` with the crosshair origin at (cx, cy). `size` is the device pixels per design unit.
    pub fn draw(&mut self, pm: &mut Pixmap, c: &Crosshair, cx: f32, cy: f32, size: f32, fx: &[Applied], g: Global, elapsed_ms: f32) {
        for (i, l) in c.layers.iter().enumerate() {
            if !l.visible {
                continue;
            }
            let r = Resolved { l, fx: fx.get(i).cloned().unwrap_or_default() };
            let f = &r.fx.fx;
            let total = size * g.scale;
            let scale = (l.scale + f.scale).max(0.01);
            let pos = rotate([l.x + f.dx, -(l.y + f.dy)], g.rotation);
            let ts = Transform::from_translate(cx + pos[0] * total, cy + pos[1] * total)
                .pre_rotate(l.rotation + f.rotation + g.rotation)
                .pre_scale(total * scale, total * scale);

            if matches!(l.kind.as_str(), "image" | "text") {
                let idx = frame_index(&l.image.delays, l.image.frames.len(), elapsed_ms);
                let (w, h) = (l.image.width.max(1.0), l.image.height.max(1.0));
                let op = ((l.opacity + f.opacity).clamp(0.0, 1.0)) * g.alpha;
                if let Some(img) = self.frame(l, idx) {
                    let (sx, sy) = (w / img.width() as f32, h / img.height() as f32);
                    let pp = PixmapPaint { opacity: op, quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
                    let its = ts.pre_scale(sx, sy).pre_translate(-(img.width() as f32) / 2.0, -(img.height() as f32) / 2.0);
                    let blur = f.blur.max(0.0) * total;
                    let img = img.as_ref();
                    draw_blurred(pm, blur, |t| t.draw_pixmap(0, 0, img, &pp, its, None));
                }
                continue;
            }

            let tint = |c: Rgba| {
                let c = Rgba(c.0, c.1, c.2, c.3 * g.alpha);
                if g.hue != 0.0 { hue_shift(c, g.hue) } else { c }
            };
            let prims = build(&r);
            // Outlines first so every line of the layer sits above every outline.
            for p in &prims {
                if let (Some((w, col, blur)), Some(path)) = (p.outline, to_path(p)) {
                    let col = tint(col);
                    let width = p.stroke.unwrap_or(0.0) + w * 2.0;
                    let device_w = w * total * scale;
                    let aa = !(c.crisp && p.bar && pixel_aligned(p, ts) && (device_w - device_w.round()).abs() < 0.01);
                    draw_blurred(pm, blur * total, |t| {
                        let st = Stroke { width, line_cap: LineCap::Butt, line_join: if p.bar { LineJoin::Miter } else { LineJoin::Round }, ..Default::default() };
                        t.stroke_path(&path, &paint(col, aa), &st, ts, None);
                    });
                }
            }
            for p in &prims {
                if let Some(path) = to_path(p) {
                    let col = tint(p.color);
                    let aa = !(c.crisp && p.bar && pixel_aligned(p, ts));
                    draw_blurred(pm, p.blur * total, |t| draw_shape(t, &path, p.stroke, p.closed, col, ts, aa));
                }
            }
        }
    }
}

pub fn frame_index(delays: &[u32], frames: usize, elapsed_ms: f32) -> usize {
    if frames <= 1 {
        return 0;
    }
    let delay = |i: usize| delays.get(i).copied().unwrap_or(100).max(20) as f32;
    let total: f32 = (0..frames).map(delay).sum();
    let mut t = elapsed_ms % total;
    for i in 0..frames {
        if t < delay(i) {
            return i;
        }
        t -= delay(i);
    }
    frames - 1
}

fn max_positive(l: &Layer, pick: impl Fn(&crate::model::Fx) -> f32) -> f32 {
    l.anim.stages.iter().map(|s| pick(&s.fx).max(0.0)).sum()
}

/// Conservative radius in design units, including everything animations can reach.
pub fn extent(c: &Crosshair) -> f32 {
    let mut radius: f32 = 4.0;
    for l in c.layers.iter().filter(|l| l.visible) {
        let grow = |p: fn(&crate::model::Fx) -> f32| if l.anim.on() { max_positive(l, p) } else { 0.0 };
        let blur = (l.lines.blur.max(l.dot.blur).max(l.outline.blur) + grow(|f| f.blur)) * 2.5;
        let outline = if l.outline.enabled { l.outline.thickness + grow(|f| f.outline) } else { 0.0 };
        let thick = l.lines.thickness + grow(|f| f.thickness);
        let body = match l.kind.as_str() {
            "cross" => {
                let lines = if l.lines.enabled {
                    let base = (l.lines.gap + grow(|f| f.gap)).abs() + (l.lines.length + grow(|f| f.length)) + thick;
                    l.lines.arm_styles.iter().fold(base, |far, s| {
                        let gap = s.gap.unwrap_or(l.lines.gap).abs() + grow(|f| f.gap);
                        let len = s.length.unwrap_or(l.lines.length) + grow(|f| f.length);
                        let th = s.thickness.unwrap_or(l.lines.thickness) + grow(|f| f.thickness);
                        far.max(gap + len + th + s.x.hypot(s.y))
                    })
                } else {
                    0.0
                };
                let dot = if l.dot.enabled { (l.dot.diameter + grow(|f| f.dot)) / 2.0 + l.dot.x.hypot(l.dot.y) } else { 0.0 };
                lines.max(dot)
            }
            "shape" => l.shape.width.max(l.shape.height) * 0.75 + l.shape.stroke + grow(|f| f.thickness),
            "image" | "text" => (l.image.width.powi(2) + l.image.height.powi(2)).sqrt() / 2.0,
            "path" => l
                .strokes
                .iter()
                .flat_map(|s| s.points.iter().map(move |p| (p[0] * p[0] + p[1] * p[1]).sqrt() + s.width))
                .fold(0.0, f32::max),
            _ => 0.0,
        };
        let reach = (l.x.abs() + grow(|f| f.dx)).hypot(l.y.abs() + grow(|f| f.dy));
        radius = radius.max(reach + (body + outline + blur) * (l.scale + grow(|f| f.scale)));
    }
    radius
}

/// Half-pixel adjustment so odd-width bars stay sharp: an odd thickness needs the origin on a pixel center.
pub fn center_bias(c: &Crosshair, size: f32) -> f32 {
    if !c.crisp {
        return 0.0;
    }
    let first = c.layers.iter().find(|l| l.visible && l.kind == "cross" && l.lines.enabled);
    match first {
        Some(l) if ((l.lines.thickness * l.scale * size).round() as i64) % 2 != 0 => 0.5,
        _ => 0.0,
    }
}

pub fn canvas_for(c: &Crosshair, size: f32, big: bool) -> (u32, u32) {
    let r = extent(c) * size * if big { 2.0 } else { 1.0 };
    let side = ((r.ceil() as u32 + 3) * 2).clamp(16, 4096);
    (side, side)
}

/// Standalone render used by previews, the stream page and exports.
pub fn to_pixmap(r: &mut Renderer, c: &Crosshair, size: f32, fx: &[Applied], elapsed_ms: f32) -> Option<Pixmap> {
    let (w, h) = canvas_for(c, size, false);
    let mut pm = Pixmap::new(w, h)?;
    let bias = center_bias(c, size);
    r.draw(&mut pm, c, w as f32 / 2.0 + bias, h as f32 / 2.0 + bias, size, fx, Global::default(), elapsed_ms);
    Some(pm)
}

/// Bounding box of one layer as [left, top, right, bottom], in design units with y pointing down.
pub fn layer_bounds(l: &Layer, fx: &Applied) -> Option<[f32; 4]> {
    if !l.visible {
        return None;
    }
    let f = &fx.fx;
    let scale = (l.scale + f.scale).max(0.01);
    let (ox, oy) = (l.x + f.dx, -(l.y + f.dy));
    let rot = l.rotation + f.rotation;
    let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    let mut add = |q: [f32; 2], pad: f32| {
        let p = rotate([q[0] * scale, q[1] * scale], rot);
        let pad = pad * scale;
        b[0] = b[0].min(ox + p[0] - pad);
        b[1] = b[1].min(oy + p[1] - pad);
        b[2] = b[2].max(ox + p[0] + pad);
        b[3] = b[3].max(oy + p[1] + pad);
    };
    if matches!(l.kind.as_str(), "image" | "text") {
        let (w, h) = (l.image.width / 2.0, l.image.height / 2.0);
        for q in [[-w, -h], [w, -h], [w, h], [-w, h]] {
            add(q, 0.0);
        }
    } else {
        let prims = build(&Resolved { l, fx: fx.clone() });
        for p in &prims {
            let pad = p.stroke.unwrap_or(0.0) / 2.0 + p.outline.map(|o| o.0).unwrap_or(0.0);
            for q in &p.pts {
                add(*q, pad);
            }
        }
    }
    (b[0] <= b[2]).then_some(b)
}

fn segment_distance(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len2 = dx * dx + dy * dy;
    let k = if len2 > 0.0 { (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0) } else { 0.0 };
    (p[0] - a[0] - k * dx).hypot(p[1] - a[1] - k * dy)
}

fn inside(p: [f32; 2], poly: &[[f32; 2]]) -> bool {
    let mut hit = false;
    let mut j = poly.len() - 1;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[j]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0] {
            hit = !hit;
        }
        j = i;
    }
    hit
}

/// Distance from a local point to the visible edge of a primitive; zero when it is on top of it.
fn prim_distance(p: &Prim, q: [f32; 2]) -> f32 {
    if p.pts.is_empty() {
        return f32::MAX;
    }
    let pad = p.stroke.unwrap_or(0.0) / 2.0 + p.outline.map_or(0.0, |o| o.0);
    if p.closed && p.stroke.is_none() && inside(q, &p.pts) {
        return 0.0;
    }
    let n = p.pts.len();
    let segments = if p.closed { n } else { n - 1 };
    let edge = (0..segments).map(|i| segment_distance(q, p.pts[i], p.pts[(i + 1) % n])).fold(f32::MAX, f32::min);
    (edge - pad).max(0.0)
}

/// The piece of a layer under a point in design units (y down), or None if the point is off the layer's pieces.
pub fn part_at(l: &Layer, x: f32, y: f32, tolerance: f32) -> Option<Part> {
    let scale = l.scale.max(0.01);
    let q = rotate([x - l.x, y + l.y], -l.rotation);
    let q = [q[0] / scale, q[1] / scale];
    let prims = build(&Resolved { l, fx: Applied::default() });
    // Later primitives are drawn on top, so they win ties.
    let mut best: Option<(f32, Part)> = None;
    for p in &prims {
        let d = prim_distance(p, q);
        if d <= tolerance / scale && best.is_none_or(|(b, _)| d <= b) {
            best = Some((d, p.part));
        }
    }
    best.map(|(_, part)| part)
}

/// Bounding box of every selectable piece of a layer, with the same axes as `layer_bounds`.
pub fn layer_parts(l: &Layer, fx: &Applied) -> Vec<(Part, [f32; 4])> {
    if !l.visible {
        return vec![];
    }
    let f = &fx.fx;
    let scale = (l.scale + f.scale).max(0.01);
    let (ox, oy) = (l.x + f.dx, -(l.y + f.dy));
    let rot = l.rotation + f.rotation;
    let prims = build(&Resolved { l, fx: fx.clone() });
    prims
        .iter()
        .filter(|p| p.part != Part::Body && !p.pts.is_empty())
        .map(|p| {
            let pad = (p.stroke.unwrap_or(0.0) / 2.0 + p.outline.map_or(0.0, |o| o.0)) * scale;
            let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for q in &p.pts {
                let v = rotate([q[0] * scale, q[1] * scale], rot);
                b[0] = b[0].min(ox + v[0] - pad);
                b[1] = b[1].min(oy + v[1] - pad);
                b[2] = b[2].max(ox + v[0] + pad);
                b[3] = b[3].max(oy + v[1] + pad);
            }
            (p.part, b)
        })
        .collect()
}

/// Index of the topmost layer with visible pixels near a point given in design units (y down).
pub fn hit_test(r: &mut Renderer, c: &Crosshair, x: f32, y: f32, zoom: f32) -> Option<usize> {
    let tolerance = 3i32;
    for i in (0..c.layers.len()).rev() {
        if !c.layers[i].visible {
            continue;
        }
        let single = Crosshair { layers: vec![c.layers[i].clone()], crisp: false, ..Default::default() };
        let pm = to_pixmap(r, &single, zoom, &[], 0.0)?;
        let (cx, cy) = ((pm.width() / 2) as i32 + (x * zoom).round() as i32, (pm.height() / 2) as i32 + (y * zoom).round() as i32);
        for dy in -tolerance..=tolerance {
            for dx in -tolerance..=tolerance {
                let (px, py) = (cx + dx, cy + dy);
                if px >= 0 && py >= 0 && pm.pixel(px as u32, py as u32).is_some_and(|p| p.alpha() > 24) {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// Resizes `pm` to a square cursor image, keeping its center. `zoom` above 1 crops the edges.
pub fn fit_square(pm: &Pixmap, side: u32, zoom: f32) -> Option<Pixmap> {
    let mut out = Pixmap::new(side, side)?;
    let k = side as f32 / pm.width().max(pm.height()) as f32;
    let scale = k.min(1.0) * if zoom > 0.0 { zoom } else { 1.0 };
    let ts = Transform::from_translate(side as f32 / 2.0, side as f32 / 2.0)
        .pre_scale(scale, scale)
        .pre_translate(-(pm.width() as f32) / 2.0, -(pm.height() as f32) / 2.0);
    let pp = PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
    out.draw_pixmap(0, 0, pm.as_ref(), &pp, ts, None);
    Some(out)
}

fn hex(c: Rgba) -> String {
    let b = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02X}{:02X}{:02X}", b(c.0), b(c.1), b(c.2))
}

fn svg_prim(p: &Prim, s: &mut String, color: Rgba, width: Option<f32>, filter: f32, defs: &mut String, fid: &mut u32) {
    let points: Vec<String> = p.pts.iter().map(|q| format!("{:.3},{:.3}", q[0], q[1])).collect();
    let tag = if p.closed { "polygon" } else { "polyline" };
    let mut attr = String::new();
    if filter > 0.0 {
        *fid += 1;
        defs.push_str(&format!(r#"<filter id="b{fid}" x="-200%" y="-200%" width="500%" height="500%"><feGaussianBlur stdDeviation="{filter:.2}"/></filter>"#));
        attr.push_str(&format!(r#" filter="url(#b{fid})""#));
    }
    match width {
        Some(w) => s.push_str(&format!(
            r#"<{tag} points="{}" fill="none" stroke="{}" stroke-opacity="{:.3}" stroke-width="{w:.3}" stroke-linejoin="round"{attr}/>"#,
            points.join(" "),
            hex(color),
            color.3
        )),
        None => s.push_str(&format!(r#"<{tag} points="{}" fill="{}" fill-opacity="{:.3}"{attr}/>"#, points.join(" "), hex(color), color.3)),
    }
}

/// Vector export; raster layers are embedded as PNG.
pub fn to_svg(c: &Crosshair) -> String {
    let side = (extent(c).ceil() + 3.0) * 2.0;
    let (mut body, mut defs, mut fid) = (String::new(), String::new(), 0u32);
    for l in c.layers.iter().filter(|l| l.visible) {
        body.push_str(&format!(r#"<g transform="translate({:.3} {:.3}) rotate({:.3}) scale({:.3})">"#, l.x, -l.y, l.rotation, l.scale));
        if matches!(l.kind.as_str(), "image" | "text") {
            if let Some(f) = l.image.frames.first() {
                body.push_str(&format!(
                    r#"<image href="data:image/png;base64,{f}" x="{:.3}" y="{:.3}" width="{:.3}" height="{:.3}" opacity="{:.3}"/>"#,
                    -l.image.width / 2.0,
                    -l.image.height / 2.0,
                    l.image.width,
                    l.image.height,
                    l.opacity
                ));
            }
        } else {
            let prims = build(&Resolved { l, fx: Applied::default() });
            for p in &prims {
                if let Some((w, col, blur)) = p.outline {
                    svg_prim(p, &mut body, col, Some(p.stroke.unwrap_or(0.0) + w * 2.0), blur, &mut defs, &mut fid);
                }
            }
            for p in &prims {
                svg_prim(p, &mut body, p.color, p.stroke, p.blur, &mut defs, &mut fid);
            }
        }
        body.push_str("</g>");
    }
    let h = side / 2.0;
    format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}" viewBox="{} {} {side} {side}"><defs>{defs}</defs>{body}</svg>"#, -h, -h)
}

/// .cur container with an embedded PNG image.
pub fn to_cur(pm: &Pixmap, hot_x: u16, hot_y: u16) -> Option<Vec<u8>> {
    let png = pm.encode_png().ok()?;
    let (w, h) = (pm.width().min(256), pm.height().min(256));
    let mut out = Vec::with_capacity(png.len() + 22);
    out.extend_from_slice(&[0, 0, 2, 0, 1, 0, (w % 256) as u8, (h % 256) as u8, 0, 0]);
    out.extend_from_slice(&hot_x.to_le_bytes());
    out.extend_from_slice(&hot_y.to_le_bytes());
    out.extend_from_slice(&(png.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(&png);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;

    fn opaque_at(pm: &Pixmap, x: u32, y: u32) -> bool {
        pm.pixel(x, y).map(|p| p.alpha() > 200).unwrap_or(false)
    }

    fn classic() -> Crosshair {
        presets().into_iter().find(|c| c.id == "classic").unwrap()
    }

    #[test]
    fn every_preset_renders_something() {
        let mut r = Renderer::default();
        for c in presets() {
            let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
            assert!(pm.pixels().iter().any(|p| p.alpha() > 0), "{} is empty", c.id);
        }
    }

    #[test]
    fn classic_arms_respect_gap_and_length() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(!opaque_at(&pm, cx, cy), "center must stay open");
        assert!(opaque_at(&pm, cx, cy - 5), "upper arm starts after the gap");
        assert!(!opaque_at(&pm, cx, cy - 11), "upper arm ends at gap + length");
        assert!(opaque_at(&pm, cx + 5, cy), "right arm");
        assert!(opaque_at(&pm, cx, cy + 5), "lower arm");
    }

    #[test]
    fn crisp_even_bars_have_no_partial_pixels() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        assert!(pm.pixels().iter().all(|p| p.alpha() == 0 || p.alpha() == 255));
    }

    #[test]
    fn tee_has_no_upper_arm_but_keeps_lower() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        c.layers[0].lines.style = "tee".into();
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(!opaque_at(&pm, cx, cy - 5));
        assert!(opaque_at(&pm, cx, cy + 5));
    }

    fn plain() -> Crosshair {
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        c
    }

    #[test]
    fn changing_one_arm_leaves_the_others_alone() {
        let mut r = Renderer::default();
        let mut c = plain();
        c.layers[0].lines.arm_styles.push(ArmStyle { index: 0, length: Some(20.0), ..Default::default() });
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(opaque_at(&pm, cx, cy - 20), "upper arm got longer");
        assert!(!opaque_at(&pm, cx + 12, cy), "right arm kept its length");
        assert!(!opaque_at(&pm, cx, cy + 12), "lower arm kept its length");
        assert!(!opaque_at(&pm, cx - 12, cy), "left arm kept its length");
    }

    #[test]
    fn one_arm_can_have_its_own_color() {
        let mut r = Renderer::default();
        let mut c = plain();
        c.layers[0].lines.arm_styles.push(ArmStyle { index: 0, color: Some("#FF0000".into()), ..Default::default() });
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        let top = pm.pixel(cx, cy - 5).unwrap();
        let right = pm.pixel(cx + 5, cy).unwrap();
        assert!(top.red() > 200 && top.green() < 40, "upper arm is red");
        assert!(right.green() > 200 && right.red() < 40, "right arm keeps the layer color");
    }

    #[test]
    fn one_arm_can_move_alone() {
        let mut r = Renderer::default();
        let mut c = plain();
        c.layers[0].lines.arm_styles.push(ArmStyle { index: 0, x: 10.0, y: 5.0, ..Default::default() });
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(!opaque_at(&pm, cx, cy - 5), "upper arm left its place");
        assert!(opaque_at(&pm, cx + 10, cy - 10), "upper arm moved right and up");
        assert!(opaque_at(&pm, cx, cy + 5), "lower arm stayed");
    }

    #[test]
    fn moved_arm_still_fits_the_canvas() {
        let mut r = Renderer::default();
        let mut c = plain();
        c.layers[0].lines.arm_styles.push(ArmStyle { index: 0, length: Some(30.0), x: 60.0, y: 40.0, ..Default::default() });
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let w = pm.width();
        let touches = pm.pixels().iter().enumerate().any(|(i, p)| {
            let (x, y) = (i as u32 % w, i as u32 / w);
            p.alpha() > 0 && (x == 0 || y == 0 || x == w - 1 || y == w - 1)
        });
        assert!(!touches);
    }

    #[test]
    fn dot_moves_on_its_own() {
        let mut r = Renderer::default();
        let mut c = plain();
        c.layers[0].dot.enabled = true;
        c.layers[0].dot.diameter = 4.0;
        c.layers[0].dot.x = 3.0;
        c.layers[0].dot.y = 12.0;
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(opaque_at(&pm, cx + 3, cy - 12));
        assert!(!opaque_at(&pm, cx, cy));
    }

    #[test]
    fn part_at_identifies_each_arm_and_the_dot() {
        let mut c = plain();
        c.layers[0].dot.enabled = true;
        let l = &c.layers[0];
        assert_eq!(part_at(l, 0.0, -6.0, 0.5), Some(Part::Arm(0)), "top");
        assert_eq!(part_at(l, 6.0, 0.0, 0.5), Some(Part::Arm(1)), "right");
        assert_eq!(part_at(l, 0.0, 6.0, 0.5), Some(Part::Arm(2)), "bottom");
        assert_eq!(part_at(l, -6.0, 0.0, 0.5), Some(Part::Arm(3)), "left");
        assert_eq!(part_at(l, 0.0, 0.0, 0.5), Some(Part::Dot), "center");
        assert_eq!(part_at(l, 7.0, 7.0, 0.5), None, "between arms");
    }

    #[test]
    fn part_at_follows_layer_position_scale_and_rotation() {
        let mut c = plain();
        let l = &mut c.layers[0];
        l.x = 20.0;
        l.y = 10.0;
        l.scale = 2.0;
        l.rotation = 90.0;
        // With a 90 degree turn, arm 0 points right; it spans 6 to 18 units from the layer center.
        assert_eq!(part_at(l, 20.0 + 12.0, -10.0, 0.5), Some(Part::Arm(0)));
        assert_eq!(part_at(l, 20.0, -10.0 + 12.0, 0.5), Some(Part::Arm(1)));
    }

    #[test]
    fn part_boxes_cover_only_their_piece() {
        let c = plain();
        let parts = layer_parts(&c.layers[0], &Applied::default());
        assert_eq!(parts.len(), 4);
        let (part, b) = parts[0];
        assert_eq!(part, Part::Arm(0));
        assert_eq!(b, [-1.0, -9.0, 1.0, -3.0], "only the top arm: gap 3, length 6, thickness 2");
    }

    #[test]
    fn hidden_arm_is_not_selectable() {
        let mut c = plain();
        c.layers[0].lines.hidden_arms = vec![0];
        assert_eq!(part_at(&c.layers[0], 0.0, -6.0, 0.5), None);
        assert_eq!(layer_parts(&c.layers[0], &Applied::default()).len(), 3);
    }

    #[test]
    fn single_arms_can_be_switched_off() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        c.layers[0].lines.hidden_arms = vec![1];
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(opaque_at(&pm, cx, cy - 5), "upper arm stays");
        assert!(!opaque_at(&pm, cx + 5, cy), "right arm is off");
        assert!(opaque_at(&pm, cx - 6, cy), "left arm stays");
    }

    #[test]
    fn decimal_thickness_changes_coverage_instead_of_snapping() {
        let coverage = |thickness: f32| {
            let mut r = Renderer::default();
            let mut c = classic();
            c.layers[0].outline.enabled = false;
            c.layers[0].lines.thickness = thickness;
            let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
            pm.pixels().iter().map(|p| p.alpha() as u32).sum::<u32>()
        };
        assert!(coverage(1.5) > coverage(1.0), "1.5 must be thicker than 1");
        assert!(coverage(1.5) < coverage(2.0), "1.5 must be thinner than 2");
        assert!(coverage(0.5) > 0, "0.5 must not disappear");
    }

    #[test]
    fn decimal_gap_moves_the_arm() {
        let start = |gap: f32| {
            let mut r = Renderer::default();
            let mut c = classic();
            c.layers[0].outline.enabled = false;
            c.layers[0].lines.gap = gap;
            let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
            pm.pixel(pm.width() / 2, pm.height() / 2 - 4).unwrap().alpha()
        };
        assert!(start(3.5) > 0 && start(3.5) < 255, "half-covered pixel at gap 3.5");
    }

    #[test]
    fn layer_bounds_cover_lines_and_outline() {
        let c = classic();
        let b = layer_bounds(&c.layers[0], &Applied::default()).unwrap();
        assert_eq!(b, [-10.0, -10.0, 10.0, 10.0], "gap 3 + length 6 + outline 1");
    }

    #[test]
    fn hidden_layer_has_no_bounds() {
        let mut c = classic();
        c.layers[0].visible = false;
        assert!(layer_bounds(&c.layers[0], &Applied::default()).is_none());
    }

    #[test]
    fn hit_test_finds_the_part_under_the_pointer() {
        let mut r = Renderer::default();
        let mut c = classic();
        let mut ring = Layer { id: "ring".into(), kind: "shape".into(), ..Default::default() };
        ring.shape.width = 60.0;
        ring.shape.height = 60.0;
        ring.outline.enabled = false;
        c.layers.push(ring);
        assert_eq!(hit_test(&mut r, &c, 0.0, -6.0, 8.0), Some(0), "arm of the lower layer");
        assert_eq!(hit_test(&mut r, &c, 30.0, 0.0, 8.0), Some(1), "edge of the ring");
        assert_eq!(hit_test(&mut r, &c, 18.0, 18.0, 8.0), None, "empty space");
    }

    #[test]
    fn y_positive_moves_up() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].lines.enabled = false;
        c.layers[0].outline.enabled = false;
        c.layers[0].dot.enabled = true;
        c.layers[0].dot.diameter = 4.0;
        c.layers[0].y = 10.0;
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        let (cx, cy) = (pm.width() / 2, pm.height() / 2);
        assert!(opaque_at(&pm, cx, cy - 10));
        assert!(!opaque_at(&pm, cx, cy + 10));
    }

    #[test]
    fn animation_extent_fits_inside_canvas() {
        let mut r = Renderer::default();
        let c = presets().into_iter().find(|c| c.id == "spread").unwrap();
        let a = crate::anim::evaluate(&c.layers[0].anim, 9999.0);
        let pm = to_pixmap(&mut r, &c, 1.0, &[a], 0.0).unwrap();
        let w = pm.width();
        let edge = pm.pixels().iter().enumerate().any(|(i, p)| {
            let (x, y) = (i as u32 % w, i as u32 / w);
            p.alpha() > 0 && (x == 0 || y == 0 || x == w - 1 || y == w - 1)
        });
        assert!(!edge, "fully opened animation must not touch the edge");
    }

    #[test]
    fn blur_softens_edges() {
        let mut r = Renderer::default();
        let mut c = classic();
        c.layers[0].outline.enabled = false;
        c.layers[0].lines.blur = 2.0;
        let pm = to_pixmap(&mut r, &c, 1.0, &[], 0.0).unwrap();
        assert!(pm.pixels().iter().any(|p| p.alpha() > 0 && p.alpha() < 255));
    }

    #[test]
    fn svg_is_well_formed_and_has_shapes() {
        let s = to_svg(&classic());
        assert!(s.starts_with("<svg") && s.ends_with("</svg>"));
        assert_eq!(s.matches("<polygon").count(), 8, "4 outlines + 4 arms");
    }

    #[test]
    fn cur_header_is_valid() {
        let pm = Pixmap::new(32, 32).unwrap();
        let cur = to_cur(&pm, 16, 15).unwrap();
        assert_eq!(&cur[0..4], &[0, 0, 2, 0]);
        assert_eq!(u16::from_le_bytes([cur[10], cur[11]]), 16);
        assert_eq!(u16::from_le_bytes([cur[12], cur[13]]), 15);
        assert_eq!(&cur[22..26], &[0x89, b'P', b'N', b'G']);
    }

    #[test]
    fn gif_frame_selection_loops() {
        assert_eq!(frame_index(&[100, 100], 2, 50.0), 0);
        assert_eq!(frame_index(&[100, 100], 2, 150.0), 1);
        assert_eq!(frame_index(&[100, 100], 2, 250.0), 0);
        assert_eq!(frame_index(&[], 1, 999.0), 0);
    }
}
