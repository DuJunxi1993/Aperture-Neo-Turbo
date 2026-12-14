//! Hand-drawn vector glyphs for the titlebar / tree header buttons.
//!
//! egui path strokes render with miter joins (no round caps/joins), so any
//! rounded corner must be baked into the point list. Each icon is defined in a
//! normalized `[-0.5, 0.5]` box centred at the origin and expanded to the
//! caller's rect; the stroke colour comes from the theme palette, so light and
//! dark variants follow automatically.

use egui::{Color32, Painter, Pos2, Rect, Shape, Stroke, Vec2};

/// The side of the square box all icons live in. Buttons are non-square
/// (e.g. 42×30), so scale by the SMALLER edge and centre the box — otherwise a
/// width-based radius overflows the button height and clips into a stray line.
/// The 0.56 factor keeps the glyph compact and centred (Linear-style), sized
/// to match the theme-toggle moon (a 7px-radius disc) for a consistent visual
/// weight across the titlebar.
fn icon_side(rect: Rect) -> f32 {
    rect.width().min(rect.height()) * 0.56
}

/// Expand a normalized point (in `[-0.5, 0.5]`) into a centred square box of
/// side `u` inside `rect`.
fn map(p: Vec2, rect: Rect, u: f32) -> Pos2 {
    Pos2::new(
        rect.center().x + p.x * u,
        rect.center().y + p.y * u,
    )
}

/// Sample a circle arc (radians) centred at `c`, radius `r`, into `out`.
fn arc_into(out: &mut Vec<Pos2>, c: Pos2, r: f32, a0: f32, a1: f32, seg: usize) {
    let n = seg.max(1) as f32;
    for i in 0..=seg {
        let t = i as f32 / n;
        let a = a0 + (a1 - a0) * t;
        out.push(c + Vec2::new(a.cos(), a.sin()) * r);
    }
}

/// Sample a quadratic Bézier from `a` through control `c` to `b` in `Vec2`
/// (normalized) space.
fn quad_into(out: &mut Vec<Vec2>, a: Vec2, c: Vec2, b: Vec2, seg: usize) {
    for i in 0..=seg {
        let t = i as f32 / seg.max(1) as f32;
        let u = 1.0 - t;
        out.push(a * (u * u) + c * (2.0 * u * t) + b * (t * t));
    }
}

/// Build a closed normalized polyline with `radius`-rounded corners, using
/// quadratic Béziers at each vertex (robust for convex+concave shapes).
fn rounded_closed(vertices: &[Vec2], radius: f32, segs: usize) -> Vec<Vec2> {
    let n = vertices.len();
    let mut out = Vec::new();
    for i in 0..n {
        let p = vertices[i];
        let prev = vertices[(i + n - 1) % n];
        let next = vertices[(i + 1) % n];
        let dir_in = (p - prev).normalized();
        let dir_out = (next - p).normalized();
        // Clamp corner radius to the nearest half-edge so short edges don't
        // produce overlapping corners.
        let r = radius.min((p - prev).length() * 0.5).min((next - p).length() * 0.5);
        let entry = p - dir_in * r;
        let exit = p + dir_out * r;
        if i == 0 {
            out.push(entry);
        }
        quad_into(&mut out, entry, p, exit, segs);
        if i == n - 1 {
            out.push(exit);
        }
    }
    out
}

/// Draw the settings gear: a toothed cog outline with a circular centre hole.
pub fn gear(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    let cx = rect.center();
    let outer_r = u * 0.46;
    let teeth = 8;
    let tooth_h = outer_r * 0.26;
    let mut pts = Vec::new();
    for i in 0..teeth {
        let a0 = (i as f32 / teeth as f32) * std::f32::consts::TAU;
        let a1 = ((i as f32 + 1.0) / teeth as f32) * std::f32::consts::TAU;
        let a_mid = (a0 + a1) * 0.5;
        // valley → tooth tip → valley (rounded transitions baked by arcs)
        arc_into(&mut pts, cx, outer_r - tooth_h, a0, a_mid - 0.05, 5);
        arc_into(&mut pts, cx, outer_r, a_mid - 0.05, a_mid + 0.05, 3);
        arc_into(&mut pts, cx, outer_r - tooth_h, a_mid + 0.05, a1, 5);
    }
    // Drop the final sample at angle TAU: in f32 it numerically equals the
    // first point (angle 0), so `closed_line` would close with a zero-length
    // degenerate edge whose miter join spikes into a stray line on the gear's
    // right side. Removing it lets the auto-close bridge the remaining arc.
    pts.pop();
    painter.add(Shape::closed_line(pts, stroke));
    painter.circle_stroke(cx, outer_r * 0.36, stroke);
}

/// Draw the help glyph: just a filled `?` (no speech-bubble outline).
pub fn help(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let c = rect.center();
    let qw = u * 0.45;
    // u/10 (not the old qw*0.46 = u*0.156, which was 2.35x the stroke every
    // other glyph uses and made the "?" read much heavier than its siblings).
    let stroke_q = Stroke::new(u / 10.0, color);
    let arc_r = qw * 0.62;
    // Horseshoe arc (the top curve of the "?"), open at the bottom.
    let arc_c = Pos2::new(c.x, c.y - u * 0.15);
    let mut qpts = Vec::new();
    arc_into(&mut qpts, arc_c, arc_r, std::f32::consts::PI * 0.92, std::f32::consts::PI * 2.08, 13);
    painter.add(Shape::line(qpts, stroke_q));
    // Descending stem into the centre, then a dot.
    let stem_top = Pos2::new(arc_c.x, arc_c.y + arc_r * 0.42);
    let stem_bot = Pos2::new(c.x, c.y + u * 0.15);
    painter.line_segment([stem_top, stem_bot], stroke_q);
    painter.circle_filled(Pos2::new(stem_bot.x, stem_bot.y + qw * 0.38), qw * 0.27, color);
}

/// Draw the home glyph: a stroked house outline (pitched rounded roof, square
/// body) with a short rounded horizontal door bar inside.
pub fn home(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    let left = -0.48;
    let right = 0.48;
    let top = -0.48;
    let bottom = 0.48;
    let verts = [
        Vec2::new(0.0, top),
        Vec2::new(right, top + 0.38),
        Vec2::new(right, bottom),
        Vec2::new(left, bottom),
        Vec2::new(left, top + 0.38),
    ];
    let pts: Vec<Pos2> = rounded_closed(&verts, 0.13, 7).iter().map(|p| map(*p, rect, u)).collect();
    painter.add(Shape::closed_line(pts, stroke));
    // Door bar: a short rounded horizontal stroke inside, near the bottom.
    let y = rect.center().y + u * 0.25;
    let half = u * 0.15;
    painter.line_segment(
        [Pos2::new(rect.center().x - half, y), Pos2::new(rect.center().x + half, y)],
        Stroke::new(u / 14.0, color),
    );
}

/// Draw a capital "A" — the tree header's "sort by name" glyph.
pub fn sort_name(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    // Two legs meeting at the apex. Drawn as TWO segments rather than one
    // 3-point polyline: a polyline puts a miter join on the apex, and at this
    // ~44 degree angle the miter extends ~0.09u past the vertex, so the "A"
    // would read taller than every other glyph despite the same nominal box.
    let (top, bottom, half_w) = (-0.46_f32, 0.46_f32, 0.36_f32);
    let apex = map(Vec2::new(0.0, top), rect, u);
    painter.line_segment([map(Vec2::new(-half_w, bottom), rect, u), apex], stroke);
    painter.line_segment([apex, map(Vec2::new(half_w, bottom), rect, u)], stroke);
    // Crossbar, positioned on the legs by linear interpolation so it always
    // meets them exactly.
    let bar_y = 0.15_f32;
    let bar_half = half_w * (bar_y - top) / (bottom - top);
    painter.line_segment(
        [
            map(Vec2::new(-bar_half, bar_y), rect, u),
            map(Vec2::new(bar_half, bar_y), rect, u),
        ],
        stroke,
    );
}

/// Draw a clock face — the tree header's "sort by creation time" glyph.
pub fn clock(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    let c = rect.center();
    let r = u * 0.46;
    let mut pts = Vec::new();
    arc_into(&mut pts, c, r, 0.0, std::f32::consts::TAU, 28);
    // The final sample equals the first in f32; dropping it avoids the
    // zero-length closing edge that spikes a miter join (same reason the gear
    // pops its last point).
    pts.pop();
    painter.add(Shape::closed_line(pts, stroke));
    // Minute hand straight up, hour hand to the right — the classic
    // unambiguous "clock" read at this size.
    painter.line_segment([c, c + Vec2::new(0.0, -r * 0.62)], stroke);
    painter.line_segment([c, c + Vec2::new(r * 0.46, 0.0)], stroke);
}

/// Draw a pencil — the tree header's "sort by modified time" glyph. A
/// diagonal body with the point at the lower-left.
pub fn pencil(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    // Unit direction from the point (lower-left) to the eraser (upper-right),
    // plus its perpendicular for the body width.
    let d = Vec2::new(1.0, -1.0).normalized();
    let n = Vec2::new(1.0, 1.0).normalized();
    let tip = Vec2::new(-0.46, 0.46);
    let half_w = 0.14;
    let body_start = tip + d * 0.27;
    let body_end = tip + d * 1.16;
    let m = |p: Vec2| map(p, rect, u);
    painter.add(Shape::closed_line(
        vec![
            m(body_start - n * half_w),
            m(body_end - n * half_w),
            m(body_end + n * half_w),
            m(body_start + n * half_w),
        ],
        stroke,
    ));
    // The two body edges converging on the point.
    painter.add(Shape::line(
        vec![
            m(body_start - n * half_w),
            m(tip),
            m(body_start + n * half_w),
        ],
        stroke,
    ));
}

// ── Glyphs that used to be literal Unicode characters ──────────────────
//
// The bottom bar drew ⏵ / ⏸ / ↻ / ⛶ and the settings menu drew ✓ as text.
// Microsoft YaHei (the app's primary UI font) has none of U+23F5, U+21BB,
// U+26F6 or U+2713, and egui's fallback fonts only cover emoji codepoints, so
// these rendered as missing-glyph boxes and the "enabled" checkmark was
// simply invisible. Drawn as paths here instead, using the same box and
// stroke weight as the rest of this file.

/// Filled triangle pointing right — slide-show "play".
pub fn play(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let c = rect.center();
    let h = u * 0.46;
    let w = u * 0.40;
    painter.add(Shape::convex_polygon(
        vec![
            Pos2::new(c.x - w * 0.5, c.y - h * 0.5),
            Pos2::new(c.x - w * 0.5, c.y + h * 0.5),
            Pos2::new(c.x + w, c.y),
        ],
        color,
        Stroke::NONE,
    ));
}

/// Two vertical bars — slide-show "pause".
pub fn pause(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let c = rect.center();
    let bar_w = u * 0.15;
    let bar_h = u * 0.92;
    let gap = u * 0.16;
    let r = egui::Rounding::same(u * 0.05);
    for side in [-1.0_f32, 1.0] {
        let centre = Pos2::new(c.x + side * (gap * 0.5 + bar_w * 0.5), c.y);
        painter.rect_filled(
            Rect::from_center_size(centre, Vec2::new(bar_w, bar_h)),
            r,
            color,
        );
    }
}

/// Circular arrow — "rotate 90°".
pub fn rotate(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    let c = rect.center();
    let r = u * 0.42;
    // Open circle, leaving a gap at the top-right where the arrowhead sits.
    let mut pts = Vec::new();
    arc_into(&mut pts, c, r, -0.45, std::f32::consts::TAU - 0.95, 26);
    painter.add(Shape::line(pts, stroke));
    // Arrowhead at the arc's start (top-right), pointing along the sweep.
    let a = -0.45_f32;
    let tip = c + Vec2::new(a.cos(), a.sin()) * r;
    let tangent = Vec2::new(-a.sin(), a.cos());
    let normal = Vec2::new(a.cos(), a.sin());
    let hw = u * 0.16;
    let hl = u * 0.16;
    painter.add(Shape::convex_polygon(
        vec![
            tip + tangent * hl,
            tip - normal * hw,
            tip + normal * hw,
        ],
        color,
        Stroke::NONE,
    ));
}

/// Four corner brackets — "fullscreen".
pub fn fullscreen(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 15.0, color);
    let c = rect.center();
    let half = u * 0.46;
    let arm = u * 0.30;
    for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let corner = Pos2::new(c.x + sx * half, c.y + sy * half);
        painter.line_segment([corner, Pos2::new(corner.x - sx * arm, corner.y)], stroke);
        painter.line_segment([corner, Pos2::new(corner.x, corner.y - sy * arm)], stroke);
    }
}

/// Checkmark — "this setting is on".
pub fn check(painter: &Painter, rect: Rect, color: Color32) {
    let u = icon_side(rect);
    let stroke = Stroke::new(u / 11.0, color);
    let m = |x: f32, y: f32| map(Vec2::new(x, y), rect, u);
    painter.add(Shape::line(
        vec![m(-0.30, 0.02), m(-0.06, 0.26), m(0.34, -0.26)],
        stroke,
    ));
}
