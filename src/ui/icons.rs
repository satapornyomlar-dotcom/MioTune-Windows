//! Crisp DPI-independent vector icons & circular avatar painter via `egui::Painter`.
//! Avoids missing system glyph boxes for transport, navigation, heart, queue, and settings icons.

use crate::core::queue::RepeatMode;
use crate::ui::theme::{ACCENT_RED, BG_PRIMARY, TEXT_PRIMARY};
use egui::{
    Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Shape, Stroke, TextureId, epaint::Vertex,
    pos2, vec2,
};
use std::f32::consts::TAU;

/// Crisp vector circular refresh arrow (`↻`) for the Topbar refresh button.
pub fn paint_refresh_icon(painter: &Painter, c: Pos2, color: Color32) {
    let r = 6.2_f32;
    let st = Stroke::new(1.7, color);
    // Draw a ~290-degree clockwise arc starting from top-right
    let steps = 18;
    let start_angle = -0.35_f32; // slightly above 3 o'clock
    let sweep = 5.05_f32; // ~290 deg
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let a = start_angle + sweep * (i as f32 / steps as f32);
        pts.push(c + vec2(a.cos() * r, a.sin() * r));
    }
    painter.add(Shape::line(pts, st));

    // Arrowhead at the leading (top-right) tip of the arc
    let tip = c + vec2((start_angle + sweep).cos() * r, (start_angle + sweep).sin() * r);
    let head = vec![
        tip + vec2(1.4, -3.2),
        tip + vec2(3.0, 2.2),
        tip + vec2(-2.6, 1.0),
    ];
    painter.add(Shape::convex_polygon(head, color, Stroke::NONE));
}

/// Crisp DPI-independent vector music note icon for thumbnail placeholders (never shows font tofu `[]`).
pub fn paint_music_note_icon(painter: &Painter, c: Pos2, size: f32, color: Color32) {
    let s = (size / 20.0).clamp(0.55, 2.5);
    let stem = Stroke::new((1.8 * s).max(1.2), color);
    // Double-beamed eighth notes
    let left_head = c + vec2(-4.2 * s, 4.6 * s);
    let right_head = c + vec2(3.8 * s, 3.2 * s);
    painter.circle_filled(left_head, 2.6 * s, color);
    painter.circle_filled(right_head, 2.6 * s, color);
    painter.line_segment(
        [left_head + vec2(2.0 * s, -0.4 * s), c + vec2(-2.2 * s, -5.0 * s)],
        stem,
    );
    painter.line_segment(
        [right_head + vec2(2.0 * s, -0.4 * s), c + vec2(5.8 * s, -6.4 * s)],
        stem,
    );
    let beam = Stroke::new((2.6 * s).max(1.8), color);
    painter.line_segment(
        [c + vec2(-2.4 * s, -5.0 * s), c + vec2(6.0 * s, -6.4 * s)],
        beam,
    );
}

/// Paints MioTune's signature red circle logo with a crisp white play triangle inside.
pub fn paint_brand_dot(painter: &Painter, center: Pos2, radius: f32) {
    painter.circle_filled(center, radius, ACCENT_RED);
    let tri = vec![
        center + vec2(-radius * 0.28, -radius * 0.42),
        center + vec2(radius * 0.48, 0.0),
        center + vec2(-radius * 0.28, radius * 0.42),
    ];
    painter.add(Shape::convex_polygon(tri, Color32::WHITE, Stroke::NONE));
}

/// Paints a circular-clipped GPU texture using a 32-segment triangle fan mesh.
pub fn paint_circular_texture(painter: &Painter, center: Pos2, radius: f32, tex_id: TextureId) {
    let mut mesh = Mesh::with_texture(tex_id);
    const SEGMENTS: usize = 36;
    mesh.vertices.push(Vertex {
        pos: center,
        uv: pos2(0.5, 0.5),
        color: Color32::WHITE,
    });
    for i in 0..=SEGMENTS {
        let angle = (i as f32 / SEGMENTS as f32) * TAU;
        let (sin, cos) = angle.sin_cos();
        mesh.vertices.push(Vertex {
            pos: pos2(center.x + cos * radius, center.y + sin * radius),
            uv: pos2(0.5 + cos * 0.5, 0.5 + sin * 0.5),
            color: Color32::WHITE,
        });
    }
    for i in 1..=SEGMENTS {
        mesh.indices.push(0);
        mesh.indices.push(i as u32);
        mesh.indices.push((i + 1) as u32);
    }
    painter.add(Shape::mesh(mesh));
}

pub fn paint_home_icon(painter: &Painter, c: Pos2, color: Color32) {
    let roof = vec![
        c + vec2(0.0, -7.5),
        c + vec2(8.0, -0.5),
        c + vec2(-8.0, -0.5),
    ];
    painter.add(Shape::convex_polygon(roof, color, Stroke::NONE));
    painter.rect_filled(
        Rect::from_min_max(c + vec2(-5.5, -1.0), c + vec2(5.5, 7.0)),
        CornerRadius::same(1),
        color,
    );
    painter.rect_filled(
        Rect::from_min_max(c + vec2(-1.8, 1.8), c + vec2(1.8, 7.0)),
        CornerRadius::ZERO,
        BG_PRIMARY,
    );
}

pub fn paint_live_icon(painter: &Painter, c: Pos2, color: Color32) {
    // Microphone capsule + stand
    painter.rect_filled(
        Rect::from_center_size(c + vec2(0.0, -2.5), vec2(5.4, 8.6)),
        CornerRadius::same(3),
        color,
    );
    let st = Stroke::new(1.6, color);
    painter.line_segment([c + vec2(-5.0, -1.5), c + vec2(-5.0, 1.5)], st);
    painter.line_segment([c + vec2(5.0, -1.5), c + vec2(5.0, 1.5)], st);
    painter.line_segment([c + vec2(-5.0, 1.5), c + vec2(-2.2, 4.0)], st);
    painter.line_segment([c + vec2(5.0, 1.5), c + vec2(2.2, 4.0)], st);
    painter.line_segment([c + vec2(-2.2, 4.0), c + vec2(2.2, 4.0)], st);
    painter.line_segment([c + vec2(0.0, 4.0), c + vec2(0.0, 7.0)], st);
    painter.line_segment([c + vec2(-3.0, 7.0), c + vec2(3.0, 7.0)], st);
}

pub fn paint_podcast_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.5, color);
    painter.circle_stroke(c + vec2(0.0, -1.0), 7.2, st);
    painter.circle_stroke(c + vec2(0.0, -1.0), 4.2, st);
    painter.circle_filled(c + vec2(0.0, -1.0), 1.8, color);
    painter.line_segment([c + vec2(0.0, 1.0), c + vec2(0.0, 7.5)], st);
}

pub fn paint_playlist_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.7, color);
    painter.line_segment([c + vec2(-7.0, -4.5), c + vec2(5.0, -4.5)], st);
    painter.line_segment([c + vec2(-7.0, 0.0), c + vec2(2.0, 0.0)], st);
    painter.line_segment([c + vec2(-7.0, 4.5), c + vec2(0.5, 4.5)], st);
    let tri = vec![
        c + vec2(2.5, 1.0),
        c + vec2(7.5, 4.0),
        c + vec2(2.5, 7.0),
    ];
    painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
}

pub fn paint_search_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.7, color);
    let lc = c + vec2(-1.4, -1.4);
    painter.circle_stroke(lc, 4.8, st);
    painter.line_segment([lc + vec2(3.5, 3.5), lc + vec2(7.2, 7.2)], st);
}

pub fn paint_settings_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.7, color);
    painter.circle_stroke(c, 4.6, st);
    painter.circle_stroke(c, 1.8, Stroke::new(1.4, color));
    for i in 0..8 {
        let a = (i as f32 / 8.0) * TAU;
        let (s, cs) = a.sin_cos();
        painter.line_segment(
            [c + vec2(cs * 5.2, s * 5.2), c + vec2(cs * 7.5, s * 7.5)],
            st,
        );
    }
}

/// Paints a crisp heart icon (`filled == true` renders solid red/colored heart; false renders outline).
pub fn paint_heart_icon(painter: &Painter, c: Pos2, size: f32, color: Color32, filled: bool) {
    let r = size * 0.27;
    let left_lobe = c + vec2(-r * 0.92, -r * 0.45);
    let right_lobe = c + vec2(r * 0.92, -r * 0.45);
    let bottom = c + vec2(0.0, size * 0.44);

    if filled {
        painter.circle_filled(left_lobe, r, color);
        painter.circle_filled(right_lobe, r, color);
        let tri = vec![
            c + vec2(-r * 1.82, -r * 0.10),
            c + vec2(r * 1.82, -r * 0.10),
            bottom,
        ];
        painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
    } else {
        let st = Stroke::new(1.5, color);
        let pts = vec![
            c + vec2(0.0, -r * 0.55),
            c + vec2(-r * 0.85, -r * 1.35),
            c + vec2(-r * 1.85, -r * 0.45),
            bottom,
            c + vec2(r * 1.85, -r * 0.45),
            c + vec2(r * 0.85, -r * 1.35),
            c + vec2(0.0, -r * 0.55),
        ];
        painter.add(Shape::line(pts, st));
    }
}

pub fn paint_more_dots_icon(painter: &Painter, c: Pos2, color: Color32) {
    for dy in [-4.5, 0.0, 4.5] {
        painter.circle_filled(c + vec2(0.0, dy), 1.5, color);
    }
}

pub fn paint_plus_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.8, color);
    painter.line_segment([c + vec2(-5.5, 0.0), c + vec2(5.5, 0.0)], st);
    painter.line_segment([c + vec2(0.0, -5.5), c + vec2(0.0, 5.5)], st);
}

pub fn paint_queue_icon(painter: &Painter, c: Pos2, color: Color32) {
    let st = Stroke::new(1.7, color);
    painter.line_segment([c + vec2(-6.5, -4.5), c + vec2(6.5, -4.5)], st);
    painter.line_segment([c + vec2(-6.5, 0.0), c + vec2(6.5, 0.0)], st);
    painter.line_segment([c + vec2(-6.5, 4.5), c + vec2(2.5, 4.5)], st);
}

/// Crisp Spotify-style diagonal microphone icon for the Synced Lyrics button on the Player Bar.
pub fn paint_lyrics_icon(painter: &Painter, c: Pos2, color: Color32, active: bool) {
    let st = Stroke::new(1.6, color);
    // Mic head at top-right, handle angled toward bottom-left
    let head = c + vec2(2.6, -2.8);
    painter.circle_stroke(head, 3.3, st);
    painter.line_segment([head + vec2(-2.2, 2.2), c + vec2(-4.8, 5.2)], st);
    painter.line_segment([c + vec2(-5.4, 3.8), c + vec2(-3.2, 6.0)], st);
    if active {
        painter.circle_filled(c + vec2(0.0, 10.0), 1.8, color);
    }
}

/// Crisp Spotify-style right-sidebar "Now Playing View" icon (framed rectangle with play triangle).
pub fn paint_now_playing_panel_icon(painter: &Painter, c: Pos2, color: Color32, active: bool) {
    let st = Stroke::new(1.5, color);
    let r = Rect::from_center_size(c, vec2(14.0, 11.0));
    painter.rect_stroke(r, CornerRadius::same(2), st, egui::StrokeKind::Inside);
    let tri = vec![
        c + vec2(-1.6, -2.6),
        c + vec2(2.8, 0.0),
        c + vec2(-1.6, 2.6),
    ];
    painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
    if active {
        painter.circle_filled(c + vec2(0.0, 10.0), 1.8, color);
    }
}

/// Paints a crisp rounded cover texture with optional hover dark scrim + white play triangle.
/// Uses `egui::Shape::Rect` with UV mapping so rounded corners cost zero extra RAM or shaders.
pub fn paint_rounded_texture(
    painter: &Painter,
    rect: Rect,
    tex_id: TextureId,
    corner_radius: u8,
) {
    painter.add(
        egui::epaint::RectShape::filled(rect, CornerRadius::same(corner_radius), Color32::WHITE)
            .with_texture(
                tex_id,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            ),
    );
}

/// Paints a subtle translucent hover scrim with a crisp white `▶` play icon over a cover thumbnail.
pub fn paint_hover_play_overlay(painter: &Painter, rect: Rect, corner_radius: u8) {
    painter.rect_filled(
        rect,
        CornerRadius::same(corner_radius),
        Color32::from_black_alpha(135),
    );
    let c = rect.center();
    let s = (rect.width().min(rect.height()) * 0.22).clamp(5.0, 11.0);
    let tri = vec![
        c + vec2(-s * 0.55, -s * 0.82),
        c + vec2(s * 0.92, 0.0),
        c + vec2(-s * 0.55, s * 0.82),
    ];
    painter.add(Shape::convex_polygon(tri, Color32::WHITE, Stroke::NONE));
}

pub fn paint_shuffle_icon(painter: &Painter, c: Pos2, color: Color32, active: bool) {
    let st = Stroke::new(1.6, color);
    // Bottom-left -> top-right
    painter.line_segment([c + vec2(-6.5, 4.2), c + vec2(5.5, -4.2)], st);
    painter.line_segment([c + vec2(2.0, -4.5), c + vec2(6.0, -4.4)], st);
    painter.line_segment([c + vec2(6.0, -4.4), c + vec2(5.5, -0.8)], st);
    // Top-left -> bottom-right (broken cleanly at crossing)
    painter.line_segment([c + vec2(-6.5, -4.2), c + vec2(-2.0, -1.2)], st);
    painter.line_segment([c + vec2(1.4, 1.3), c + vec2(5.5, 4.2)], st);
    painter.line_segment([c + vec2(2.0, 4.5), c + vec2(6.0, 4.4)], st);
    painter.line_segment([c + vec2(6.0, 4.4), c + vec2(5.5, 0.8)], st);
    if active {
        painter.circle_filled(c + vec2(0.0, 10.0), 1.8, color);
    }
}

pub fn paint_prev_icon(painter: &Painter, c: Pos2, color: Color32) {
    painter.rect_filled(
        Rect::from_min_max(c + vec2(-6.8, -5.8), c + vec2(-4.4, 5.8)),
        CornerRadius::same(1),
        color,
    );
    let tri = vec![
        c + vec2(-3.8, 0.0),
        c + vec2(6.4, -6.0),
        c + vec2(6.4, 6.0),
    ];
    painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
}

pub fn paint_next_icon(painter: &Painter, c: Pos2, color: Color32) {
    let tri = vec![
        c + vec2(-6.4, -6.0),
        c + vec2(3.8, 0.0),
        c + vec2(-6.4, 6.0),
    ];
    painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
    painter.rect_filled(
        Rect::from_min_max(c + vec2(4.4, -5.8), c + vec2(6.8, 5.8)),
        CornerRadius::same(1),
        color,
    );
}

/// Paints the white circular Play/Pause transport button (with dark icon inside, matching legacy MioTune!).
pub fn paint_play_pause_circle(
    painter: &Painter,
    c: Pos2,
    radius: f32,
    is_playing: bool,
    enabled: bool,
    hovered: bool,
) {
    let bg = if !enabled {
        Color32::from_rgb(0x45, 0x45, 0x45)
    } else if hovered {
        Color32::from_rgb(0xE8, 0xE8, 0xE8)
    } else {
        TEXT_PRIMARY
    };
    let fg = Color32::from_rgb(0x0B, 0x0B, 0x0B);

    painter.circle_filled(c, radius, bg);
    if is_playing {
        painter.rect_filled(
            Rect::from_min_max(c + vec2(-5.4, -6.8), c + vec2(-1.8, 6.8)),
            CornerRadius::same(1),
            fg,
        );
        painter.rect_filled(
            Rect::from_min_max(c + vec2(1.8, -6.8), c + vec2(5.4, 6.8)),
            CornerRadius::same(1),
            fg,
        );
    } else {
        let tri = vec![
            c + vec2(-4.2, -7.2),
            c + vec2(7.6, 0.0),
            c + vec2(-4.2, 7.2),
        ];
        painter.add(Shape::convex_polygon(tri, fg, Stroke::NONE));
    }
}

pub fn paint_repeat_icon(painter: &Painter, c: Pos2, color: Color32, mode: RepeatMode) {
    let st = Stroke::new(1.6, color);
    // Top bar + right arrow
    painter.line_segment([c + vec2(-6.0, -4.2), c + vec2(5.6, -4.2)], st);
    painter.line_segment([c + vec2(-6.0, -4.2), c + vec2(-6.0, -0.5)], st);
    painter.line_segment([c + vec2(2.8, -6.8), c + vec2(6.0, -4.2)], st);
    painter.line_segment([c + vec2(2.8, -1.6), c + vec2(6.0, -4.2)], st);
    // Bottom bar + left arrow
    painter.line_segment([c + vec2(6.0, 4.2), c + vec2(-5.6, 4.2)], st);
    painter.line_segment([c + vec2(6.0, 4.2), c + vec2(6.0, 0.5)], st);
    painter.line_segment([c + vec2(-2.8, 1.6), c + vec2(-6.0, 4.2)], st);
    painter.line_segment([c + vec2(-2.8, 6.8), c + vec2(-6.0, 4.2)], st);

    if mode == RepeatMode::One {
        let badge = c + vec2(7.0, -6.5);
        painter.circle_filled(badge, 5.2, ACCENT_RED);
        painter.text(
            badge,
            egui::Align2::CENTER_CENTER,
            "1",
            egui::FontId::proportional(8.5),
            Color32::WHITE,
        );
    }
    if mode != RepeatMode::Off {
        painter.circle_filled(c + vec2(0.0, 10.0), 1.8, color);
    }
}

pub fn paint_speaker_icon(painter: &Painter, c: Pos2, color: Color32, volume: f32) {
    painter.rect_filled(
        Rect::from_min_max(c + vec2(-6.5, -2.5), c + vec2(-2.8, 2.5)),
        CornerRadius::same(1),
        color,
    );
    let cone = vec![
        c + vec2(-4.0, 0.0),
        c + vec2(1.5, -5.5),
        c + vec2(1.5, 5.5),
    ];
    painter.add(Shape::convex_polygon(cone, color, Stroke::NONE));

    if volume <= 0.005 {
        let x_st = Stroke::new(1.5, ACCENT_RED);
        painter.line_segment([c + vec2(3.5, -2.8), c + vec2(7.8, 2.8)], x_st);
        painter.line_segment([c + vec2(7.8, -2.8), c + vec2(3.5, 2.8)], x_st);
    } else {
        let wave_st = Stroke::new(1.4, color);
        painter.line_segment([c + vec2(4.2, -2.6), c + vec2(4.2, 2.6)], wave_st);
        if volume > 0.45 {
            painter.line_segment([c + vec2(6.8, -4.4), c + vec2(6.8, 4.4)], wave_st);
        }
    }
}

/// Custom YouTube Music / MioTune style sleek slider:
/// - Thin rounded track (`4px` height, `#383838` base, `#ff0033` active fill)
/// - Crisp solid **white** circular knob (no bulky black egui handle), expanding smoothly on hover/drag
/// - Supports bipolar fill (from `0.0` center) automatically when range spans negative to positive (e.g. EQ).
pub fn sleek_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
    step: Option<f32>,
) -> egui::Response {
    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(f32::EPSILON);

    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, 20.0), egui::Sense::click_and_drag());
    let pad_x = 7.0;
    let track_min_x = rect.min.x + pad_x;
    let track_max_x = (rect.max.x - pad_x).max(track_min_x + 1.0);
    let track_w = track_max_x - track_min_x;

    let interacted = resp.is_pointer_button_down_on() || resp.dragged() || resp.clicked();
    if interacted
        && let Some(pointer) = resp
            .interact_pointer_pos()
            .or_else(|| ui.ctx().pointer_interact_pos())
    {
        let frac = ((pointer.x - track_min_x) / track_w).clamp(0.0, 1.0);
        let mut next = min + frac * span;
        if let Some(s) = step
            && s > 0.0
        {
            next = (next / s).round() * s;
        }
        next = next.clamp(min, max);
        if (next - *value).abs() > 1e-4 {
            *value = next;
            resp.mark_changed();
        }
        ui.ctx().request_repaint();
    }

    let hovered_or_dragged =
        resp.hovered() || resp.dragged() || resp.is_pointer_button_down_on();
    if hovered_or_dragged {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let target_frac = ((*value - min) / span).clamp(0.0, 1.0);
    let anim_time = if resp.dragged() || resp.is_pointer_button_down_on() {
        0.035
    } else {
        0.10
    };
    let frac = ui
        .ctx()
        .animate_value_with_time(resp.id.with("visual_frac"), target_frac, anim_time)
        .clamp(0.0, 1.0);
    let cy = rect.center().y;
    let target_track_h = if hovered_or_dragged { 4.5 } else { 3.5 };
    let track_h = ui
        .ctx()
        .animate_value_with_time(resp.id.with("track_h"), target_track_h, 0.08);
    let track_rect = Rect::from_min_max(
        pos2(track_min_x, cy - track_h * 0.5),
        pos2(track_max_x, cy + track_h * 0.5),
    );

    let painter = ui.painter();
    painter.rect_filled(
        track_rect,
        CornerRadius::same(2),
        Color32::from_rgb(0x3A, 0x3A, 0x3A),
    );

    let knob_x = track_min_x + track_w * frac;
    if min < 0.0 && max > 0.0 {
        // Bipolar fill from zero-center (EQ bands)
        let zero_x = track_min_x + track_w * ((0.0 - min) / span).clamp(0.0, 1.0);
        let (fx0, fx1) = if knob_x >= zero_x {
            (zero_x, knob_x)
        } else {
            (knob_x, zero_x)
        };
        if (fx1 - fx0) > 0.5 {
            painter.rect_filled(
                Rect::from_min_max(
                    pos2(fx0, track_rect.min.y),
                    pos2(fx1, track_rect.max.y),
                ),
                CornerRadius::same(2),
                ACCENT_RED,
            );
        }
        // Subtle zero tick mark
        painter.line_segment(
            [pos2(zero_x, cy - 4.0), pos2(zero_x, cy + 4.0)],
            Stroke::new(1.0, Color32::from_rgb(0x66, 0x66, 0x66)),
        );
    } else if (knob_x - track_min_x) > 0.5 {
        painter.rect_filled(
            Rect::from_min_max(
                track_rect.min,
                pos2(knob_x, track_rect.max.y),
            ),
            CornerRadius::same(2),
            ACCENT_RED,
        );
    }

    // Crisp solid white circular knob with soft drop-shadow halo
    let target_knob_r = if resp.dragged() || resp.is_pointer_button_down_on() {
        7.0
    } else if resp.hovered() {
        6.5
    } else {
        5.5
    };
    let knob_r = ui
        .ctx()
        .animate_value_with_time(resp.id.with("knob_r"), target_knob_r, 0.08);
    let knob_center = pos2(knob_x, cy);
    painter.circle_filled(
        knob_center,
        knob_r + 1.4,
        Color32::from_black_alpha(95),
    );
    painter.circle_filled(knob_center, knob_r, Color32::WHITE);

    resp
}
