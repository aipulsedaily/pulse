//! Painted icons & button primitives (D35, D23-D25) - zero-behavior split
//! from gui/mod.rs.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Plus,
    Minus,
    /// Folder outline — the launcher's directory rows (the old titlebar
    /// new-folder button died with D13).
    Folder,
    Terminal,
    // Icon::Kill died with the bar's kill button (task #22): lifecycle
    // actions live on the sidebar row's context menu now.
    Close,
    Grid,
    Search,
    ChevronUp,
    ChevronDown,
    DensityComfortable,
    DensityCompact,
    WinMin,
    WinMax,
    WinRestore,
    /// Panel with a left column — the sidebar collapse/expand toggle.
    Sidebar,
    /// Two offset rounded rects — copy the command text (P2).
    Copy,
    /// A document with lines — copy the block's output text (P2).
    CopyLines,
    /// ¾ circle arc + arrowhead — re-run the command (P2).
    Rerun,
    /// Three stacked bars — the header blocks-panel toggle (P2).
    Blocks,
    /// Clock face (circle + two hands) — the strip history toggle (P4).
    History,
    /// `>_` prompt mark — launcher shell rows (selector §9).
    Shell,
    /// Four-point spark — launcher Claude rows (selector §9).
    ClaudeSpark,
    /// Diagonal pen — inline rename (§5.4, task #22).
    Pencil,
    /// Three horizontal lines with offset round knobs — the settings entry
    /// point (task #33 G5: reads as "tune" at any size; a gear needs 8+
    /// teeth to survive 14px).
    Sliders,
    /// Up arrow (shaft + head) — the #34 update-ready affordance in the
    /// sidebar row and collapsed rail. Reads at 11px.
    UpdateArrow,
}

pub(super) fn lerp_col(a: Color32, b: Color32, t: f32) -> Color32 {
    a.lerp_to_gamma(b, t.clamp(0.0, 1.0))
}

/// Draw an icon centered in `rect` from painter primitives — no glyph fonts (D35).
pub(super) fn draw_icon(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32) {
    draw_icon_stroked(painter, rect, icon, color, 1.5);
}

/// The caption trio's one stroke weight: min/max/restore always drew at
/// ~1.2px while the caption ✕ drew at the default 1.5 — the close glyph
/// read bolder than its neighbours on every frame of the app.
const CAPTION_STROKE: f32 = 1.2;

/// `draw_icon` with an explicit stroke width for the line-drawn glyphs.
fn draw_icon_stroked(painter: &egui::Painter, rect: Rect, icon: Icon, color: Color32, width: f32) {
    let c = rect.center();
    let r = rect.width().min(rect.height()) / 2.0;
    let stroke = Stroke::new(width, color);
    match icon {
        Icon::Plus => {
            painter.line_segment([c - Vec2::new(r, 0.0), c + Vec2::new(r, 0.0)], stroke);
            painter.line_segment([c - Vec2::new(0.0, r), c + Vec2::new(0.0, r)], stroke);
        }
        Icon::Minus => {
            painter.line_segment([c - Vec2::new(r, 0.0), c + Vec2::new(r, 0.0)], stroke);
        }
        Icon::Grid => {
            // 2×2 rounded squares.
            let g = r * 0.35;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let cc = c + Vec2::new(sx * r * 0.5, sy * r * 0.5);
                let sq = Rect::from_center_size(cc, Vec2::splat(g * 2.0));
                painter.rect_stroke(sq, CornerRadius::same(1), stroke, StrokeKind::Inside);
            }
        }
        Icon::Search => {
            let ring = c - Vec2::new(r * 0.2, r * 0.2);
            painter.circle_stroke(ring, r * 0.6, stroke);
            let a = ring + Vec2::new(r * 0.45, r * 0.45);
            painter.line_segment([a, c + Vec2::new(r * 0.9, r * 0.9)], stroke);
        }
        Icon::ChevronUp => {
            painter.line_segment([c + Vec2::new(-r * 0.7, r * 0.35), c + Vec2::new(0.0, -r * 0.35)], stroke);
            painter.line_segment([c + Vec2::new(0.0, -r * 0.35), c + Vec2::new(r * 0.7, r * 0.35)], stroke);
        }
        Icon::ChevronDown => {
            painter.line_segment([c + Vec2::new(-r * 0.7, -r * 0.35), c + Vec2::new(0.0, r * 0.35)], stroke);
            painter.line_segment([c + Vec2::new(0.0, r * 0.35), c + Vec2::new(r * 0.7, -r * 0.35)], stroke);
        }
        Icon::DensityComfortable => {
            // Two tall bars with a gap — roomy rows.
            for sy in [-0.45, 0.45] {
                let bar = Rect::from_center_size(
                    c + Vec2::new(0.0, sy * r),
                    Vec2::new(r * 1.6, r * 0.5),
                );
                painter.rect_filled(bar, CornerRadius::same(1), color);
            }
        }
        Icon::DensityCompact => {
            // Three thin lines close together — dense rows.
            for sy in [-0.6, 0.0, 0.6] {
                painter.line_segment(
                    [c + Vec2::new(-r * 0.8, sy * r), c + Vec2::new(r * 0.8, sy * r)],
                    stroke,
                );
            }
        }
        Icon::Sidebar => {
            // Window outline with a left column, à la every modern sidebar toggle.
            let outer = Rect::from_center_size(c, Vec2::new(r * 1.9, r * 1.6));
            painter.rect_stroke(outer, CornerRadius::same(2), stroke, StrokeKind::Inside);
            let div_x = outer.min.x + outer.width() * 0.38;
            painter.line_segment(
                [Pos2::new(div_x, outer.min.y + 1.5), Pos2::new(div_x, outer.max.y - 1.5)],
                stroke,
            );
        }
        Icon::WinMin => {
            // As wide as the maximize box beside it (1.6r): at the full
            // 2r it read as the widest of the three caption glyphs.
            painter.line_segment(
                [Pos2::new(c.x - r * 0.8, c.y), Pos2::new(c.x + r * 0.8, c.y)],
                Stroke::new(CAPTION_STROKE, color),
            );
        }
        Icon::WinMax => {
            let sq = Rect::from_center_size(c, Vec2::splat(r * 1.6));
            painter.rect_stroke(sq, CornerRadius::ZERO, Stroke::new(CAPTION_STROKE, color), StrokeKind::Inside);
        }
        Icon::WinRestore => {
            let s = r * 1.4;
            let back = Rect::from_min_size(
                Pos2::new(c.x - s * 0.35, c.y - s * 0.5),
                Vec2::splat(s * 0.85),
            );
            let front = Rect::from_min_size(
                Pos2::new(c.x - s * 0.5, c.y - s * 0.35),
                Vec2::splat(s * 0.85),
            );
            let st = Stroke::new(CAPTION_STROKE, color);
            stroke_behind(painter, back, front, CornerRadius::ZERO, st);
            painter.rect_stroke(front, CornerRadius::ZERO, st, StrokeKind::Inside);
        }
        Icon::Folder => {
            // Inside its slot like every other glyph (it used to span 3.2r —
            // 22px in a 14px slot — and sat wider than the column of `>_`
            // marks above it in the launcher).
            let w = r * 0.95;
            let body = Rect::from_min_max(
                Pos2::new(c.x - w, c.y - r * 0.45),
                Pos2::new(c.x + w, c.y + r * 0.75),
            );
            painter.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
            // Tab: rises off the body's top-left, steps down at ~45%.
            let tab_y = c.y - r * 0.8;
            painter.line_segment(
                [Pos2::new(c.x - w + 0.75, c.y - r * 0.45), Pos2::new(c.x - w + 0.75, tab_y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - w + 0.75, tab_y), Pos2::new(c.x - r * 0.15, tab_y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - r * 0.15, tab_y), Pos2::new(c.x + r * 0.15, c.y - r * 0.45)],
                stroke,
            );
        }
        Icon::Shell => {
            // `>_` prompt mark: chevron + baseline underscore.
            let s = r * 0.9;
            painter.line_segment(
                [c + Vec2::new(-s, -s * 0.55), c + Vec2::new(-s * 0.3, 0.0)],
                stroke,
            );
            painter.line_segment(
                [c + Vec2::new(-s * 0.3, 0.0), c + Vec2::new(-s, s * 0.55)],
                stroke,
            );
            painter.line_segment(
                [c + Vec2::new(0.0, s * 0.55), c + Vec2::new(s, s * 0.55)],
                stroke,
            );
        }
        Icon::ClaudeSpark => {
            // Four-point spark: + with a shorter ×.
            let s = r * 0.9;
            let d = s * 0.5;
            painter.line_segment([c - Vec2::new(0.0, s), c + Vec2::new(0.0, s)], stroke);
            painter.line_segment([c - Vec2::new(s, 0.0), c + Vec2::new(s, 0.0)], stroke);
            painter.line_segment([c - Vec2::new(d, d), c + Vec2::new(d, d)], stroke);
            painter.line_segment([c + Vec2::new(-d, d), c + Vec2::new(d, -d)], stroke);
        }
        Icon::Terminal => {
            let box_rect = rect.shrink(rect.width() * 0.08);
            painter.rect_stroke(box_rect, CornerRadius::same(4), stroke, StrokeKind::Inside);
            let p = box_rect.min + Vec2::new(box_rect.width() * 0.22, box_rect.height() * 0.34);
            let mid = p + Vec2::new(box_rect.width() * 0.22, box_rect.height() * 0.16);
            painter.line_segment([p, mid], stroke);
            painter.line_segment(
                [mid, p + Vec2::new(0.0, box_rect.height() * 0.32)],
                stroke,
            );
            painter.line_segment(
                [
                    box_rect.min + Vec2::new(box_rect.width() * 0.52, box_rect.height() * 0.66),
                    box_rect.min + Vec2::new(box_rect.width() * 0.78, box_rect.height() * 0.66),
                ],
                stroke,
            );
        }
        Icon::Close => {
            let d = r * 0.8;
            painter.line_segment([c - Vec2::splat(d), c + Vec2::splat(d)], stroke);
            painter.line_segment(
                [c + Vec2::new(-d, d), c + Vec2::new(d, -d)],
                stroke,
            );
        }
        Icon::Copy => {
            let s = r * 1.3;
            let back = Rect::from_min_size(
                Pos2::new(c.x - s * 0.75, c.y - s * 0.75),
                Vec2::splat(s * 1.05),
            );
            let front = Rect::from_min_size(
                Pos2::new(c.x - s * 0.3, c.y - s * 0.3),
                Vec2::splat(s * 1.05),
            );
            stroke_behind(painter, back, front, CornerRadius::same(2), stroke);
            painter.rect_stroke(front, CornerRadius::same(2), stroke, StrokeKind::Inside);
        }
        Icon::CopyLines => {
            let w = r * 1.5;
            let h = r * 1.9;
            let doc = Rect::from_center_size(c, Vec2::new(w, h));
            painter.rect_stroke(doc, CornerRadius::same(2), stroke, StrokeKind::Inside);
            for sy in [-0.22f32, 0.0, 0.22] {
                painter.line_segment(
                    [
                        Pos2::new(doc.min.x + w * 0.25, c.y + sy * h),
                        Pos2::new(doc.max.x - w * 0.25, c.y + sy * h),
                    ],
                    stroke,
                );
            }
        }
        Icon::Rerun => {
            // ¾ arc, gap across the top, arrowhead on the arc's clockwise
            // end (~10:30) pointing clockwise into the gap: ↻. The head used
            // to sit on the OTHER end with its barbs aimed forward, which
            // read as a crooked fork rather than an arrow.
            let rad = r * 0.8;
            use std::f32::consts::{FRAC_PI_2, TAU};
            let start = -FRAC_PI_2 + TAU * 0.08;
            let end = start + TAU * 0.79;
            let pts: Vec<Pos2> = (0..=20)
                .map(|i| {
                    let t = start + i as f32 / 20.0 * (end - start);
                    Pos2::new(c.x + rad * t.cos(), c.y + rad * t.sin())
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
            let tip = Pos2::new(c.x + rad * end.cos(), c.y + rad * end.sin());
            for barb in rerun_barbs(end) {
                painter.line_segment([tip, tip + barb * (r * 0.5)], stroke);
            }
        }
        Icon::Blocks => {
            for sy in [-0.62f32, 0.0, 0.62] {
                let bar = Rect::from_center_size(
                    c + Vec2::new(0.0, sy * r),
                    Vec2::new(r * 1.7, r * 0.42),
                );
                painter.rect_filled(bar, CornerRadius::same(1), color);
            }
        }
        Icon::History => {
            // Clock face: ring + minute hand up, hour hand right-down.
            painter.circle_stroke(c, r * 0.85, stroke);
            painter.line_segment([c, c + Vec2::new(0.0, -r * 0.5)], stroke);
            painter.line_segment([c, c + Vec2::new(r * 0.4, r * 0.18)], stroke);
        }
        Icon::Pencil => {
            // Diagonal pencil: shaft from the writing tip (bottom-left) to
            // the eraser end (top-right), plus a ferrule tick across the
            // shaft near the top.
            let s = r * 0.9;
            let tip = c + Vec2::new(-s, s);
            let cap = c + Vec2::new(s * 0.75, -s * 0.75);
            painter.line_segment([tip, cap], stroke);
            let back = cap + Vec2::new(-s * 0.3, s * 0.3);
            painter.line_segment(
                [back + Vec2::new(-s * 0.22, -s * 0.22), back + Vec2::new(s * 0.22, s * 0.22)],
                stroke,
            );
        }
        Icon::Sliders => {
            // Three rails with a filled knob each, knobs offset so the
            // glyph reads as "tune" (never a gear — G5).
            let w = r * 0.95;
            for (kx, dy) in [(0.35f32, -0.6f32), (-0.4, 0.0), (0.15, 0.6)] {
                let y = c.y + dy * r;
                painter.line_segment(
                    [Pos2::new(c.x - w, y), Pos2::new(c.x + w, y)],
                    stroke,
                );
                painter.circle_filled(Pos2::new(c.x + kx * w, y), 2.2, color);
            }
        }
        Icon::UpdateArrow => {
            let top = c - Vec2::new(0.0, r * 0.9);
            painter.line_segment([c + Vec2::new(0.0, r * 0.9), top], stroke);
            painter.line_segment([top, top + Vec2::new(-r * 0.6, r * 0.6)], stroke);
            painter.line_segment([top, top + Vec2::new(r * 0.6, r * 0.6)], stroke);
        }
    }
}

/// Unit barb directions for an arrowhead at angle `end` of a clockwise arc
/// (screen space, y down): the backward tangent rotated ±40°, so both barbs
/// trail BEHIND the tip, symmetric about the arc.
fn rerun_barbs(end: f32) -> [Vec2; 2] {
    // Clockwise tangent at `end` is (-sin, cos); backward is its negation.
    let back = Vec2::new(end.sin(), -end.cos());
    let spread = 40f32.to_radians();
    [spread, -spread].map(|a| {
        let (s, co) = a.sin_cos();
        Vec2::new(back.x * co - back.y * s, back.x * s + back.y * co)
    })
}

/// Gap between a "behind" outline and the outline in front of it.
const BEHIND_GAP: f32 = 1.0;

/// The four regions of `bounds` outside `hole` (left/right full-height
/// strips, top/bottom bands between them) — disjoint, so a stroke clipped
/// to each is painted exactly once.
fn outside_regions(bounds: Rect, hole: Rect) -> [Rect; 4] {
    let (b, h) = (bounds, hole);
    [
        Rect::from_min_max(b.min, Pos2::new(h.min.x, b.max.y)),
        Rect::from_min_max(Pos2::new(h.max.x, b.min.y), b.max),
        Rect::from_min_max(Pos2::new(h.min.x, b.min.y), Pos2::new(h.max.x, h.min.y)),
        Rect::from_min_max(Pos2::new(h.min.x, h.max.y), Pos2::new(h.max.x, b.max.y)),
    ]
}

/// Outline `back` only where `front` does not cover it (two-sheet glyphs:
/// Copy, WinRestore). These used to punch the front sheet out with a BG
/// fill, which showed as a dark square on every non-BG surface — the hovered
/// caption button, a block's hover-action pill. Clipping keeps the glyph
/// transparent on whatever it sits on.
fn stroke_behind(painter: &egui::Painter, back: Rect, front: Rect, radius: CornerRadius, stroke: Stroke) {
    let bounds = back.expand(stroke.width + 1.0);
    for clip in outside_regions(bounds, front.expand(BEHIND_GAP)) {
        if clip.is_positive() {
            painter
                .with_clip_rect(clip)
                .rect_stroke(back, radius, stroke, StrokeKind::Inside);
        }
    }
}

/// Panel-nav icon button that renders visibly disabled (TEXT_FAINT, no hover
/// fill) when `enabled` is false — still discoverable, hover text explains.
/// Returns true on click while enabled.
pub(super) fn nav_icon_button(
    ui: &mut egui::Ui,
    icon: Icon,
    enabled: bool,
    hover_enabled: &str,
    hover_disabled: &str,
) -> bool {
    if enabled {
        // r3-07 (integrated): an enabled nav glyph rests at TEXT_SECONDARY —
        // at icon_button's TEXT_MUTED the Blocks ^/v read as disabled next
        // to their TEXT_FAINT disabled form.
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
        let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
        if t > 0.0 {
            ui.painter().rect_filled(rect, CornerRadius::same(6), OV_HOVER.gamma_multiply(t));
        }
        draw_icon(ui.painter(), rect.shrink(8.0), icon, nav_glyph_color(true, t));
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(hover_enabled)
            .clicked()
    } else {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::hover());
        draw_icon(ui.painter(), rect.shrink(8.0), icon, nav_glyph_color(false, 0.0));
        resp.on_hover_text(hover_disabled);
        false
    }
}

/// A nav glyph's colour: enabled rests at TEXT_SECONDARY and warms to TEXT
/// on hover (`t`); disabled is TEXT_FAINT.
fn nav_glyph_color(enabled: bool, t: f32) -> Color32 {
    if enabled {
        lerp_col(TEXT_SECONDARY, TEXT, t)
    } else {
        TEXT_FAINT
    }
}

/// Destructive-hover wash derived from DANGER (N2: the RGB was hand-inlined
/// at three sites — a palette change must never drift them silently). `t` is
/// the 0..1 hover animation; alpha ramps to 30.
pub(super) fn danger_wash(t: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(DANGER.r(), DANGER.g(), DANGER.b(), (30.0 * t) as u8)
}

/// 28x28 icon button (D25). `danger` gives it a red hover/glyph.
pub(super) fn icon_button(ui: &mut egui::Ui, icon: Icon, danger: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
    let painter = ui.painter();
    if t > 0.0 {
        let fill = if danger {
            danger_wash(t)
        } else {
            OV_HOVER.gamma_multiply(t)
        };
        painter.rect_filled(rect, CornerRadius::same(6), fill);
    }
    let rest = if danger { DANGER } else { TEXT_MUTED };
    let hot = if danger { DANGER_HOVER } else { TEXT };
    draw_icon(painter, rect.shrink(8.0), icon, lerp_col(rest, hot, t));
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The window close button's hover fill: a deeper red than DANGER so the
/// light ✕ on it keeps 3:1 (WCAG 1.4.11 for icons). TEXT on the coral
/// DANGER was 2.5:1 — the ✕ washed into the fill.
const CAPTION_CLOSE_HOVER: Color32 = Color32::from_rgb(0xD9, 0x3A, 0x55);

/// Painted window caption button (~46px, full titlebar height). `danger` gives
/// the close button a red hover fill (V1).
pub(super) fn caption_button(ui: &mut egui::Ui, rect: Rect, icon: Icon, danger: bool) -> egui::Response {
    // Keyed on the button's role, never its x: the x moves with every
    // window resize (and on maximize/restore), which minted a fresh widget
    // id — and a fresh hover animation — each time.
    let slot = match icon {
        Icon::WinMin => 0u8,
        Icon::WinMax | Icon::WinRestore => 1,
        _ => 2,
    };
    let resp = ui.interact(rect, Id::new(("caption", slot, danger)), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
    if t > 0.0 {
        let fill = if danger {
            CAPTION_CLOSE_HOVER.gamma_multiply(t)
        } else {
            SURFACE_2.gamma_multiply(t)
        };
        ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    }
    // The glyph rides the same fade as the fill (the close ✕ used to snap
    // to pure white on the first hovered frame while the red fill was
    // still fading in). TEXT, never pure white (D7).
    let col = lerp_col(TEXT_SECONDARY, TEXT, t);
    let g = Rect::from_center_size(rect.center(), Vec2::splat(16.0));
    draw_icon_stroked(ui.painter(), g, icon, col, CAPTION_STROKE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Tiny 18px transparent icon button for the sidebar footer (V-B). Hover
/// lifts a soft OV_HOVER pill under the glyph (it was the one button with
/// no hover fill — a 14px glyph shifting one grey step was hard to confirm
/// under the pointer).
pub(super) fn footer_glyph(ui: &mut egui::Ui, icon: Icon) -> egui::Response {
    footer_glyph_enabled(ui, icon, true)
}

/// `footer_glyph` with a disabled form: TEXT_FAINT, no hover pill, no hand,
/// never clicks (the font stepper at its ends — a live-looking glyph that
/// silently does nothing reads as broken). The tooltip still shows.
pub(super) fn footer_glyph_enabled(ui: &mut egui::Ui, icon: Icon, enabled: bool) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(18.0), sense);
    let t = ui
        .ctx()
        .animate_bool_with_time(resp.id, enabled && resp.hovered(), HOVER_T);
    if t > 0.0 {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), OV_HOVER.gamma_multiply(t));
    }
    let col = if enabled { lerp_col(TEXT_MUTED, TEXT_SECONDARY, t) } else { TEXT_FAINT };
    draw_icon(ui.painter(), rect.shrink(2.0), icon, col);
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Small right-anchored pill showing an unread burst count (V-B). `amber` tints
/// it as an attention badge; otherwise it's a quiet surface pill.
pub(super) fn burst_badge(painter: &egui::Painter, right_center: Pos2, label: &str, amber: bool) {
    let (fill, fg) = if amber {
        (ATTENTION, ON_ACCENT)
    } else {
        (SURFACE_3, TEXT_SECONDARY)
    };
    // 11px: the 1x readability floor (10px counts read as specks).
    let galley = painter.layout_no_wrap(label.to_string(), FontId::proportional(11.0), fg);
    let w = (galley.size().x + 10.0).max(16.0);
    let h = 16.0;
    let rect = Rect::from_min_max(
        Pos2::new(right_center.x - w, right_center.y - h / 2.0),
        Pos2::new(right_center.x, right_center.y + h / 2.0),
    );
    painter.rect_filled(rect, CornerRadius::same(8), fill);
    painter.galley(
        Pos2::new(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        fg,
    );
}

/// Full-width ghost button with an optional leading icon (D22/D24).
pub(super) fn ghost_button(ui: &mut egui::Ui, width: f32, label: &str, icon: Option<Icon>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::click());
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
    let painter = ui.painter();
    if resp.is_pointer_button_down_on() {
        painter.rect_filled(rect, CornerRadius::same(8), OV_PRESSED);
    } else if t > 0.0 {
        painter.rect_filled(rect, CornerRadius::same(8), SURFACE_2.gamma_multiply(t));
    }
    let fg = lerp_col(TEXT_SECONDARY, TEXT, t);
    let mut x = rect.min.x + 10.0;
    if let Some(icon) = icon {
        let ir = Rect::from_min_size(Pos2::new(x, rect.center().y - 7.0), Vec2::splat(14.0));
        draw_icon(painter, ir, icon, fg);
        x += 20.0;
    }
    painter.text(
        Pos2::new(x, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        fg,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

// ───────────────────── S3: the button tokens (section 08) ─────────────────────
// ONE primary, ONE secondary (ghost) and ONE danger button, in two sizes,
// for every surface: dialogs, Settings, cards, banners, the question lane,
// the dashboard, toasts. Judges found three primary styles (26/32/44px,
// navy vs white labels); every button now comes from here. Every enabled
// label meets WCAG AA (4.5:1) on its own fill or on the surfaces a ghost
// rests on — pinned by `button_tokens_meet_wcag_aa` below.

/// A button's role (S3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BtnKind {
    /// Filled ACCENT, ON_ACCENT label (6:1): the one affirmative action of
    /// a surface, or the marked default of a choice (Yes/No: the default
    /// is Primary, the other Secondary).
    Primary,
    /// Ghost: no fill at rest, a soft OV_HOVER lift on hover;
    /// TEXT_SECONDARY label warming toward TEXT. Cancel/No/Close and every
    /// quiet verb. `btn_tone` gives it an ACCENT/DANGER label.
    Secondary,
    /// Filled DANGER, ON_ACCENT label (6.4:1): a destructive confirm.
    Danger,
}

/// A button's scale (S3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BtnSize {
    /// 32px tall, 13px label, 14px side padding, radius 8, min 64px wide:
    /// dialog footers, cards, empty states.
    Regular,
    /// 26px tall, 12px label, 10px side padding, radius 6: inline rows,
    /// strips, banners, toasts, the question lane.
    Compact,
}

impl BtnSize {
    pub(super) fn height(self) -> f32 {
        match self {
            BtnSize::Regular => 32.0,
            BtnSize::Compact => 26.0,
        }
    }
    fn font_px(self) -> f32 {
        match self {
            BtnSize::Regular => 13.0,
            BtnSize::Compact => 12.0,
        }
    }
    fn pad_x(self) -> f32 {
        match self {
            BtnSize::Regular => 14.0,
            BtnSize::Compact => 10.0,
        }
    }
    fn radius(self) -> u8 {
        match self {
            BtnSize::Regular => 8,
            BtnSize::Compact => 6,
        }
    }
    fn min_w(self) -> f32 {
        match self {
            BtnSize::Regular => 64.0,
            BtnSize::Compact => 0.0,
        }
    }
}

/// DANGER's pressed step (DANGER pressed onto itself read as a dead click).
const DANGER_PRESSED: Color32 = Color32::from_rgb(0xE8, 0x4A, 0x5B);

/// The label font: filled buttons set it semibold (a label ON a fill reads
/// lighter than the same weight on the card), ghosts regular.
fn btn_font(kind: BtnKind, size: BtnSize) -> FontId {
    match kind {
        BtnKind::Primary | BtnKind::Danger => semibold(size.font_px()),
        BtnKind::Secondary => FontId::proportional(size.font_px()),
    }
}

/// (fill, label) of a button in a given state: `hover` is the 0..1 hover
/// animation. A ghost's fill is an overlay (it lifts whatever it rests on);
/// `tone` (Secondary only) is its rest label colour. Exposed so a surface
/// that must paint a button itself (a fixed-rect hit target) still paints
/// THE token.
pub(super) fn btn_colors(
    kind: BtnKind,
    tone: Color32,
    enabled: bool,
    hover: f32,
    pressed: bool,
) -> (Color32, Color32) {
    if !enabled {
        return match kind {
            BtnKind::Secondary => (Color32::TRANSPARENT, TEXT_FAINT),
            BtnKind::Primary | BtnKind::Danger => (SURFACE_2, TEXT_MUTED),
        };
    }
    match kind {
        BtnKind::Primary => {
            let fill = if pressed { ACCENT_PRESSED } else { lerp_col(ACCENT, ACCENT_HOVER, hover) };
            (fill, ON_ACCENT)
        }
        BtnKind::Danger => {
            let fill = if pressed { DANGER_PRESSED } else { lerp_col(DANGER, DANGER_HOVER, hover) };
            (fill, ON_ACCENT)
        }
        // A DANGER-toned ghost is an armed two-click confirm ("End it",
        // "Click again to restore"): it keeps a red wash at rest, so the
        // armed state reads without the pointer on it.
        BtnKind::Secondary if tone == DANGER || tone == DANGER_HOVER => {
            (danger_wash(hover.max(0.45)), ghost_text_color(tone, hover))
        }
        BtnKind::Secondary => {
            let fill = if pressed { OV_PRESSED } else { OV_HOVER.gamma_multiply(hover) };
            (fill, ghost_text_color(tone, hover))
        }
    }
}

/// The size a button of this label takes (for callers that reserve room).
pub(super) fn btn_size(ui: &egui::Ui, kind: BtnKind, size: BtnSize, label: &str) -> Vec2 {
    let w = ui
        .painter()
        .layout_no_wrap(label.to_string(), btn_font(kind, size), TEXT)
        .size()
        .x;
    Vec2::new((w + 2.0 * size.pad_x()).max(size.min_w()).round(), size.height())
}

/// THE button (S3): `kind` at `size`, label-sized, enabled.
pub(super) fn btn(ui: &mut egui::Ui, kind: BtnKind, size: BtnSize, label: &str) -> egui::Response {
    btn_full(ui, kind, size, label, enabled_tone(kind), true)
}

/// `btn` with an enabled flag: a disabled button stays visible (never a
/// live-looking control that does nothing), senses no click and shows no
/// hand.
pub(super) fn btn_enabled(
    ui: &mut egui::Ui,
    kind: BtnKind,
    size: BtnSize,
    label: &str,
    enabled: bool,
) -> egui::Response {
    btn_full(ui, kind, size, label, enabled_tone(kind), enabled)
}

/// A Secondary (ghost) button with a toned label: ACCENT for a quiet
/// affirmative verb (Wake, Attach, Restore), DANGER for an armed two-click
/// confirm, TEXT_MUTED for a deliberately quiet one. Same geometry and
/// hover as `btn(.., Secondary, ..)`.
pub(super) fn btn_tone(ui: &mut egui::Ui, size: BtnSize, label: &str, tone: Color32) -> egui::Response {
    btn_full(ui, BtnKind::Secondary, size, label, tone, true)
}

fn enabled_tone(kind: BtnKind) -> Color32 {
    match kind {
        BtnKind::Secondary => TEXT_SECONDARY,
        BtnKind::Primary | BtnKind::Danger => ON_ACCENT,
    }
}

/// A button's full look: role, scale, label tone (Secondary) and enabled.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct BtnSpec {
    pub(super) kind: BtnKind,
    pub(super) size: BtnSize,
    pub(super) tone: Color32,
    pub(super) enabled: bool,
}

impl BtnSpec {
    pub(super) fn new(kind: BtnKind, size: BtnSize) -> Self {
        Self { kind, size, tone: enabled_tone(kind), enabled: true }
    }
}

fn btn_full(
    ui: &mut egui::Ui,
    kind: BtnKind,
    size: BtnSize,
    label: &str,
    tone: Color32,
    enabled: bool,
) -> egui::Response {
    let sz = btn_size(ui, kind, size, label);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(sz, sense);
    paint_btn(ui, rect, &resp, BtnSpec { tone, enabled, ..BtnSpec::new(kind, size) }, label);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Paint the token into a rect the caller allocated (and sensed) itself.
pub(super) fn paint_btn(ui: &egui::Ui, rect: Rect, resp: &egui::Response, spec: BtnSpec, label: &str) {
    let BtnSpec { kind, size, tone, enabled } = spec;
    // Hover eases at the shared HOVER_T like every other control.
    let t = ui
        .ctx()
        .animate_bool_with_time(resp.id, enabled && resp.hovered(), HOVER_T);
    let pressed = enabled && resp.is_pointer_button_down_on();
    let (fill, text_col) = btn_colors(kind, tone, enabled, t, pressed);
    let painter = ui.painter();
    let radius = size.radius();
    if fill.a() > 0 {
        painter.rect_filled(rect, CornerRadius::same(radius), fill);
    }
    if enabled && kind != BtnKind::Secondary {
        // 1px top inner highlight (D23) — a sheen ON the pill, so it spans
        // only the pill's flat top: inset by the corner radius (inset less,
        // it overhung the corners as two tiny horns outside the curve).
        let r = f32::from(radius);
        painter.line_segment(
            [
                Pos2::new(rect.min.x + r, rect.min.y + 0.5),
                Pos2::new(rect.max.x - r, rect.min.y + 0.5),
            ],
            Stroke::new(1.0, Color32::from_white_alpha(38)),
        );
    }
    let galley = painter.layout_no_wrap(label.to_string(), btn_font(kind, size), text_col);
    painter.galley_with_override_text_color(
        Pos2::new(
            (rect.center().x - galley.size().x / 2.0).round(),
            (rect.center().y - galley.size().y / 2.0).round(),
        ),
        galley,
        text_col,
    );
}

/// Accent-filled primary button (D23) — the S3 Regular Primary (`danger`:
/// the Regular Danger). A disabled button stays visible and senses no click.
pub(super) fn primary_button(ui: &mut egui::Ui, label: &str, danger: bool, enabled: bool) -> egui::Response {
    let kind = if danger { BtnKind::Danger } else { BtnKind::Primary };
    btn_enabled(ui, kind, BtnSize::Regular, label, enabled)
}

/// A ghost button's label colour at hover amount `t`: accent and danger
/// labels warm to their own hover step; neutral labels brighten toward TEXT.
fn ghost_text_color(color: Color32, t: f32) -> Color32 {
    if color == ACCENT {
        lerp_col(ACCENT, ACCENT_HOVER, t)
    } else if color == DANGER || color == DANGER_HOVER {
        lerp_col(color, DANGER_HOVER, t)
    } else {
        lerp_col(color, TEXT, t * 0.6)
    }
}

/// Transparent ghost button sized to its label (D24) — the S3 Regular
/// Secondary with a toned label (`color`: TEXT_SECONDARY for Cancel/No,
/// ACCENT/DANGER for a toned verb).
pub(super) fn ghost_button_auto(ui: &mut egui::Ui, label: &str, color: Color32) -> egui::Response {
    btn_tone(ui, BtnSize::Regular, label, color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::theme::contrast_ratio;

    /// Composite a translucent (premultiplied) overlay onto an opaque base.
    fn over(base: Color32, top: Color32) -> Color32 {
        let k = 1.0 - f32::from(top.a()) / 255.0;
        let ch = |b: u8, t: u8| (f32::from(t) + f32::from(b) * k).round().min(255.0) as u8;
        Color32::from_rgb(ch(base.r(), top.r()), ch(base.g(), top.g()), ch(base.b(), top.b()))
    }

    /// r3-07 (integrated): an enabled nav glyph at rest is distinct from
    /// its disabled form and readable (it rested at TEXT_MUTED, which read
    /// as disabled beside TEXT_FAINT).
    #[test]
    fn enabled_nav_glyph_reads_enabled() {
        assert_eq!(nav_glyph_color(true, 0.0), TEXT_SECONDARY);
        assert_eq!(nav_glyph_color(true, 1.0), TEXT);
        assert_eq!(nav_glyph_color(false, 0.0), TEXT_FAINT);
    }

    /// The surfaces a button or readable text rests on.
    const SURFACES: [(Color32, &str); 5] = [
        (BG, "BG"),
        (TERM_BG, "TERM_BG"),
        (SURFACE, "SURFACE"),
        (SURFACE_2, "SURFACE_2"),
        (SURFACE_3, "SURFACE_3 (dialog card)"),
    ];

    /// S3: every ENABLED button label meets WCAG AA (4.5:1) — the filled
    /// kinds on their own fill at rest, hovered and pressed; the ghost
    /// (neutral, ACCENT- and DANGER-toned) on every surface it rests on,
    /// with its hover overlay applied.
    #[test]
    fn button_tokens_meet_wcag_aa() {
        for kind in [BtnKind::Primary, BtnKind::Danger] {
            for (hover, pressed) in [(0.0, false), (1.0, false), (1.0, true)] {
                let (fill, label) = btn_colors(kind, ON_ACCENT, true, hover, pressed);
                let r = contrast_ratio(label, fill);
                assert!(r >= 4.5, "{kind:?} hover={hover} pressed={pressed}: {r:.2}:1");
            }
        }
        for tone in [TEXT_SECONDARY, ACCENT, DANGER] {
            for (bg, name) in SURFACES {
                for hover in [0.0, 1.0] {
                    let (fill, label) = btn_colors(BtnKind::Secondary, tone, true, hover, false);
                    let under = over(bg, fill);
                    let r = contrast_ratio(label, under);
                    assert!(r >= 4.5, "Secondary tone {tone:?} on {name} hover={hover}: {r:.2}:1");
                }
            }
        }
    }

    /// Readable text tokens meet WCAG AA on every surface they sit on
    /// (judges: "systematically dim muted text, < 3.5:1"; the old TEXT_MUTED
    /// #6B7185 was 3.1:1 on the dialog card).
    #[test]
    fn text_tokens_meet_wcag_aa() {
        for text in [TEXT, TEXT_SECONDARY, TEXT_MUTED] {
            for (bg, name) in SURFACES {
                let r = contrast_ratio(text, bg);
                assert!(r >= 4.5, "{text:?} on {name}: {r:.2}:1");
            }
        }
        // The hierarchy survives the lift: MUTED stays a clear step under
        // SECONDARY, and FAINT (decoration only) under MUTED.
        assert!(contrast_ratio(TEXT_SECONDARY, SURFACE_3) > contrast_ratio(TEXT_MUTED, SURFACE_3) + 1.5);
        assert!(contrast_ratio(TEXT_MUTED, SURFACE_3) > contrast_ratio(TEXT_FAINT, SURFACE_3) + 2.0);
    }

    /// The window close ✕ stays legible on its hover fill (3:1 for icons).
    #[test]
    fn close_caption_glyph_reads_on_its_hover() {
        let r = contrast_ratio(TEXT, CAPTION_CLOSE_HOVER);
        assert!(r >= 3.0, "{r:.2}:1");
    }

    /// One frame of a button under `pointer` (pressed or not); returns its
    /// response rect and whether it clicked.
    fn button_frame(
        ctx: &egui::Context,
        pointer: Option<Pos2>,
        click: bool,
        add: &dyn Fn(&mut egui::Ui) -> egui::Response,
    ) -> (Rect, bool) {
        let mut events = Vec::new();
        if let Some(p) = pointer {
            events.push(egui::Event::PointerMoved(p));
            if click {
                for pressed in [true, false] {
                    events.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
            events,
            ..Default::default()
        };
        let mut out = (Rect::NOTHING, false);
        let _ = ctx.run_ui(raw, |ui| {
            let r = add(ui);
            out = (r.rect, r.clicked());
        });
        out
    }

    /// S3 geometry: every path to a button lands on the token's size — the
    /// dialogs' primary_button / ghost_button_auto and the lifecycle
    /// surfaces' compact_primary (it was a hand-painted 26px pill with its
    /// own 12px padding: one of the "three primary styles").
    #[test]
    fn every_button_path_uses_the_token_geometry() {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        let regular = BtnSize::Regular.height();
        let compact = BtnSize::Compact.height();
        type AddBtn = Box<dyn Fn(&mut egui::Ui) -> egui::Response>;
        let cases: Vec<(&str, BtnKind, BtnSize, AddBtn)> = vec![
            ("primary_button", BtnKind::Primary, BtnSize::Regular, Box::new(|ui| primary_button(ui, "Sleep 3 terminals", false, true))),
            ("primary_button danger", BtnKind::Danger, BtnSize::Regular, Box::new(|ui| primary_button(ui, "Sleep 3 terminals", true, true))),
            ("ghost_button_auto", BtnKind::Secondary, BtnSize::Regular, Box::new(|ui| ghost_button_auto(ui, "Sleep 3 terminals", TEXT_SECONDARY))),
            ("compact_primary", BtnKind::Primary, BtnSize::Compact, Box::new(|ui| super::super::lifecycle_ui::compact_primary(ui, "Sleep 3 terminals"))),
            ("row_ghost_button", BtnKind::Secondary, BtnSize::Compact, Box::new(|ui| super::super::settings::row_ghost_button(ui, "Sleep 3 terminals", TEXT_SECONDARY))),
        ];
        for (name, kind, size, add) in &cases {
            let (rect, _) = button_frame(&ctx, None, false, add.as_ref());
            let mut want = Vec2::ZERO;
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| want = btn_size(ui, *kind, *size, "Sleep 3 terminals"));
            assert_eq!(rect.size(), want, "{name} must be the {kind:?}/{size:?} token");
        }
        assert_eq!((regular, compact), (32.0, 26.0));
    }

    /// A disabled button stays visible but never clicks; an enabled one
    /// does.
    #[test]
    fn disabled_button_never_clicks() {
        for enabled in [true, false] {
            let ctx = egui::Context::default();
            install_fonts(&ctx);
            let add = move |ui: &mut egui::Ui| btn_enabled(ui, BtnKind::Primary, BtnSize::Regular, "Create", enabled);
            let (rect, _) = button_frame(&ctx, None, false, &add);
            assert!(rect.width() >= 64.0, "visible either way");
            button_frame(&ctx, Some(rect.center()), false, &add);
            let (_, clicked) = button_frame(&ctx, Some(rect.center()), true, &add);
            assert_eq!(clicked, enabled);
        }
    }

    /// An armed (DANGER-toned) ghost keeps its red wash at rest; a neutral
    /// ghost has no fill at rest.
    #[test]
    fn armed_ghost_reads_armed_at_rest() {
        let (armed, _) = btn_colors(BtnKind::Secondary, DANGER, true, 0.0, false);
        assert!(armed.a() > 0, "armed confirm shows its wash without the pointer");
        let (neutral, _) = btn_colors(BtnKind::Secondary, TEXT_SECONDARY, true, 0.0, false);
        assert_eq!(neutral.a(), 0, "ghost: nothing at rest");
    }

    /// Paint one icon into a throwaway context; return every shape.
    fn painted(icon: Icon, rect: Rect) -> Vec<egui::epaint::ClippedShape> {
        let ctx = egui::Context::default();
        let out = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_icon(ui.painter(), rect, icon, TEXT);
        });
        out.shapes
    }

    /// The two-sheet glyphs are transparent: no filled shape at all (the
    /// old BG punch-out showed as a dark square on any non-BG surface).
    #[test]
    fn two_sheet_glyphs_never_fill() {
        let rect = Rect::from_min_size(Pos2::new(40.0, 40.0), Vec2::splat(16.0));
        for icon in [Icon::Copy, Icon::WinRestore] {
            let shapes = painted(icon, rect);
            assert!(!shapes.is_empty());
            for s in &shapes {
                if let egui::Shape::Rect(r) = &s.shape {
                    assert_eq!(r.fill, Color32::TRANSPARENT, "no punch-out fill");
                }
            }
        }
    }

    /// The clip regions around a front sheet: never overlapping the hole or
    /// each other, and together covering the rest of the bounds.
    #[test]
    fn outside_regions_partition_the_bounds() {
        let bounds = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(20.0, 20.0));
        let hole = Rect::from_min_max(Pos2::new(6.0, 8.0), Pos2::new(25.0, 25.0));
        let regions = outside_regions(bounds, hole);
        for (i, a) in regions.iter().enumerate() {
            if a.is_positive() {
                assert!(!a.intersects(hole.shrink(0.01)), "region {i} cuts into the hole");
            }
            for b in regions.iter().skip(i + 1) {
                if a.is_positive() && b.is_positive() {
                    assert!(a.intersect(*b).area() <= 0.0, "regions overlap");
                }
            }
        }
        for x in 0..20 {
            for y in 0..20 {
                let p = Pos2::new(x as f32 + 0.5, y as f32 + 0.5);
                if !hole.contains(p) {
                    assert!(
                        regions.iter().any(|r| r.is_positive() && r.contains(p)),
                        "{p:?} uncovered"
                    );
                }
            }
        }
    }

    /// The Rerun arrowhead's barbs trail BEHIND the tip (against the
    /// clockwise direction of travel) and sit symmetric about it.
    #[test]
    fn rerun_barbs_trail_the_tip() {
        use std::f32::consts::{FRAC_PI_2, TAU};
        let end = -FRAC_PI_2 + TAU * 0.08 + TAU * 0.79;
        let forward = Vec2::new(-end.sin(), end.cos());
        let [a, b] = rerun_barbs(end);
        for v in [a, b] {
            assert!((v.length() - 1.0).abs() < 1e-4, "unit barbs");
            assert!(v.dot(forward) < -0.5, "barb {v:?} must trail, not lead");
        }
        assert!((a.dot(forward) - b.dot(forward)).abs() < 1e-4, "symmetric about the path");
        assert!(a.dot(b) < 0.99, "two distinct barbs");
    }

    /// Ghost labels warm within their own family on hover.
    #[test]
    fn ghost_text_color_families() {
        assert_eq!(ghost_text_color(ACCENT, 1.0), ACCENT_HOVER);
        assert_eq!(ghost_text_color(DANGER, 1.0), DANGER_HOVER);
        assert_eq!(ghost_text_color(TEXT_SECONDARY, 0.0), TEXT_SECONDARY);
        let hot = ghost_text_color(TEXT_SECONDARY, 1.0);
        assert!(hot.r() > TEXT_SECONDARY.r() && hot.r() <= TEXT.r(), "neutral brightens toward TEXT");
    }
}
