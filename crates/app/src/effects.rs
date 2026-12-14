//! Linear-style decorative painters: a soft EdgeShine around selected
//! elements (gradient edge that fades to transparent). Drawn with egui's
//! `egui::Painter` — no GPU textures, so cost is negligible.

use egui::{Color32, Mesh, Painter, Pos2, Rect, Shape, Vec2};

/// Draw a "Linear-style" 4-edge gradient highlight around `rect` — a
/// fade-from-accent to fully-transparent strip on each edge. `accent` is
/// the dominant color (e.g. selection indigo), `alpha` is the max alpha
/// at the inner edge. Implemented as 4 thin meshes so the gradient flows
/// inward cleanly on all four sides.
pub fn paint_edge_shine(painter: &Painter, rect: Rect, accent: Color32, alpha: u8) {
    let w = rect.width();
    let h = rect.height();
    if w < 6.0 || h < 6.0 || alpha == 0 {
        return;
    }
    let inner = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 0);
    let outer = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), alpha);
    // Top edge
    let mut mesh = Mesh::with_texture(egui::TextureId::default());
    push_quad(
        &mut mesh,
        [
            rect.left_top(),
            Pos2::new(rect.right(), rect.top()),
            rect.right_top() + Vec2::new(0.0, 2.0),
            rect.left_top() + Vec2::new(0.0, 2.0),
        ],
        [outer, outer, inner, inner],
    );
    painter.add(Shape::mesh(mesh));
    // Bottom edge
    let mut mesh = Mesh::with_texture(egui::TextureId::default());
    push_quad(
        &mut mesh,
        [
            Pos2::new(rect.left(), rect.bottom() - 2.0),
            Pos2::new(rect.right(), rect.bottom() - 2.0),
            rect.right_bottom(),
            rect.left_bottom(),
        ],
        [inner, inner, outer, outer],
    );
    painter.add(Shape::mesh(mesh));
    // Left edge
    let mut mesh = Mesh::with_texture(egui::TextureId::default());
    push_quad(
        &mut mesh,
        [
            rect.left_top(),
            Pos2::new(rect.left() + 2.0, rect.top()),
            Pos2::new(rect.left() + 2.0, rect.bottom()),
            rect.left_bottom(),
        ],
        [outer, inner, inner, outer],
    );
    painter.add(Shape::mesh(mesh));
    // Right edge
    let mut mesh = Mesh::with_texture(egui::TextureId::default());
    push_quad(
        &mut mesh,
        [
            Pos2::new(rect.right() - 2.0, rect.top()),
            rect.right_top(),
            rect.right_bottom(),
            Pos2::new(rect.right() - 2.0, rect.bottom()),
        ],
        [inner, outer, outer, inner],
    );
    painter.add(Shape::mesh(mesh));
}

fn push_quad(mesh: &mut Mesh, pts: [Pos2; 4], colors: [Color32; 4]) {
    let uvs = [
        Pos2::new(0.0, 0.0),
        Pos2::new(1.0, 0.0),
        Pos2::new(1.0, 1.0),
        Pos2::new(0.0, 1.0),
    ];
    for i in 0..4 {
        mesh.vertices.push(egui::epaint::Vertex {
            pos: pts[i],
            uv: uvs[i],
            color: colors[i],
        });
    }
    mesh.indices
        .extend_from_slice(&[0u32, 1, 2, 0, 2, 3].map(|i| mesh.vertices.len() as u32 - 4 + i));
}
