//! Whole-row lists for the small floating panels (r3-07, spec S4): the
//! History popup and the Blocks panel.
//!
//! An egui `ScrollArea` scrolls by pixels, so a list taller than its viewport
//! always showed a row sliced in half at an edge. These lists scroll by WHOLE
//! ROWS instead: the viewport is exactly `visible × pitch` tall, the wheel
//! steps it a row at a time, and a soft fade at an edge says "more this way".
//! The scroll state is pure (unit-tested); `show` paints and routes the wheel.

use egui::{Color32, Pos2, Rect, Sense, Ui, Vec2};

/// Height of the soft fade painted at an edge the list continues past.
pub(crate) const FADE_H: f32 = 12.0;

/// Whole-row scroll position. `off` counts the rows hidden past the list's
/// ANCHORED end: the top for a newest-first list (Blocks), the bottom for a
/// newest-at-the-bottom list (History, S2). A bottom-anchored list therefore
/// stays pinned to its newest row as rows arrive.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RowScroll {
    pub off: usize,
    /// Wheel travel not yet worth a whole row (points, signed).
    acc: f32,
    pub bottom_anchored: bool,
}

impl RowScroll {
    pub fn bottom() -> Self {
        Self { bottom_anchored: true, ..Self::default() }
    }

    /// The deepest `off` that still fills the viewport.
    fn max_off(n: usize, visible: usize) -> usize {
        n.saturating_sub(visible)
    }

    /// First display row (top of the viewport) for `n` rows, `visible` shown.
    pub fn top(&self, n: usize, visible: usize) -> usize {
        let off = self.off.min(Self::max_off(n, visible));
        if self.bottom_anchored {
            Self::max_off(n, visible) - off
        } else {
            off
        }
    }

    /// Set the viewport's first display row (clamped).
    fn set_top(&mut self, top: usize, n: usize, visible: usize) {
        let top = top.min(Self::max_off(n, visible));
        self.off = if self.bottom_anchored {
            Self::max_off(n, visible) - top
        } else {
            top
        };
    }

    /// Wheel input: `dy` in points, egui's sign (positive = the content
    /// moves down, i.e. the view travels toward the top of the list). Whole
    /// rows only; the remainder carries to the next event, and it is dropped
    /// at a limit so a flick past the end does not have to be unwound.
    pub fn wheel(&mut self, dy: f32, pitch: f32, n: usize, visible: usize) {
        if pitch <= 0.0 || n <= visible {
            self.acc = 0.0;
            return;
        }
        self.acc += dy;
        let rows = (self.acc / pitch).trunc();
        if rows == 0.0 {
            return;
        }
        self.acc -= rows * pitch;
        let top = self.top(n, visible) as i64 - rows as i64;
        let max = Self::max_off(n, visible) as i64;
        if top <= 0 || top >= max {
            self.acc = 0.0;
        }
        self.set_top(top.clamp(0, max) as usize, n, visible);
    }

    /// Scroll the least distance that puts display row `d` fully in view.
    pub fn reveal(&mut self, d: usize, n: usize, visible: usize) {
        if visible == 0 {
            return;
        }
        let top = self.top(n, visible);
        if d < top {
            self.set_top(d, n, visible);
        } else if d >= top + visible {
            self.set_top(d + 1 - visible, n, visible);
        }
    }
}

/// How many whole rows fit in `room` points at `pitch`, capped at `cap` and
/// at `n` (at least one row whenever there is a row).
pub(crate) fn visible_rows(n: usize, cap: usize, room: f32, pitch: f32) -> usize {
    let fit = if pitch > 0.0 { (room / pitch).floor().max(1.0) as usize } else { 1 };
    n.min(cap).min(fit)
}

/// The geometry of one `show` call.
#[derive(Clone, Copy)]
pub(crate) struct ListSpec {
    /// Rows in the list.
    pub n: usize,
    /// Rows shown (see `visible_rows`).
    pub visible: usize,
    /// Row pitch in points.
    pub pitch: f32,
    pub width: f32,
    /// The panel fill the edge fades blend into.
    pub host: Color32,
}

/// Paint `visible` whole rows of an `n`-row list at `pitch` in a `width`
/// wide block allocated at the cursor. `row(ui, d, rect)` paints display row
/// `d` (0 = top) into `rect`. The wheel over the block steps `scroll`; a
/// fade marks an edge the list continues past; a thin thumb shows only while
/// the pointer is over a list that scrolls (S5: chrome on hover).
pub(crate) fn show(
    ui: &mut Ui,
    scroll: &mut RowScroll,
    spec: ListSpec,
    mut row: impl FnMut(&mut Ui, usize, Rect),
) {
    let ListSpec { n, visible, pitch, width, host } = spec;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, visible as f32 * pitch), Sense::hover());
    let over = resp.contains_pointer();
    if over && n > visible {
        let dy = ui.ctx().input_mut(|i| {
            let d = i.smooth_scroll_delta.y;
            i.smooth_scroll_delta.y = 0.0;
            d
        });
        if dy != 0.0 {
            scroll.wheel(dy, pitch, n, visible);
        }
    }
    let top = scroll.top(n, visible);
    for k in 0..visible.min(n.saturating_sub(top)) {
        let r = Rect::from_min_size(
            Pos2::new(rect.min.x, rect.min.y + k as f32 * pitch),
            Vec2::new(width, pitch),
        );
        row(ui, top + k, r);
    }
    let p = ui.painter().with_clip_rect(rect);
    if top > 0 {
        fade(&p, Rect::from_min_size(rect.min, Vec2::new(width, FADE_H)), host, true);
    }
    if top + visible < n {
        fade(
            &p,
            Rect::from_min_max(Pos2::new(rect.min.x, rect.max.y - FADE_H), rect.max),
            host,
            false,
        );
    }
    if over && n > visible {
        let h = (rect.height() * visible as f32 / n as f32).max(14.0);
        let span = rect.height() - h;
        let y = rect.min.y + span * top as f32 / (n - visible) as f32;
        p.rect_filled(
            Rect::from_min_size(Pos2::new(rect.max.x - 3.0, y), Vec2::new(2.0, h)),
            egui::CornerRadius::same(1),
            super::TEXT_FAINT,
        );
    }
}

/// A vertical fade from `host` (opaque at the list's edge) to transparent.
fn fade(p: &egui::Painter, rect: Rect, host: Color32, solid_top: bool) {
    let (top, bottom) = if solid_top {
        (host, Color32::TRANSPARENT)
    } else {
        (Color32::TRANSPARENT, host)
    };
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    p.add(mesh);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bottom_anchored_list_opens_on_its_newest_rows() {
        let s = RowScroll::bottom();
        assert_eq!(s.top(20, 8), 12, "rows 12..20 shown: the bottom of the list");
        assert_eq!(s.top(5, 8), 0, "a short list shows everything");
        let t = RowScroll::default();
        assert_eq!(t.top(20, 8), 0);
    }

    #[test]
    fn the_wheel_steps_whole_rows_and_stops_at_the_ends() {
        let mut s = RowScroll::bottom();
        s.wheel(10.0, 22.0, 20, 8);
        assert_eq!(s.top(20, 8), 12, "less than a row: no step yet");
        s.wheel(14.0, 22.0, 20, 8);
        assert_eq!(s.top(20, 8), 11, "24pt carried: one row up");
        s.wheel(50.0 * 10.0, 22.0, 20, 8);
        assert_eq!(s.top(20, 8), 0, "clamped at the top");
        s.wheel(-22.0, 22.0, 20, 8);
        assert_eq!(s.top(20, 8), 1, "the flick past the end was not banked");
        s.wheel(-22.0 * 100.0, 22.0, 20, 8);
        assert_eq!(s.top(20, 8), 12, "clamped at the bottom");
        // A list that fits never scrolls.
        let mut f = RowScroll::bottom();
        f.wheel(500.0, 22.0, 5, 8);
        assert_eq!(f.top(5, 8), 0);
    }

    #[test]
    fn reveal_moves_the_least_distance() {
        let mut s = RowScroll::bottom();
        s.reveal(15, 20, 8);
        assert_eq!(s.top(20, 8), 12, "already in view: no move");
        s.reveal(3, 20, 8);
        assert_eq!(s.top(20, 8), 3, "above: becomes the top row");
        s.reveal(19, 20, 8);
        assert_eq!(s.top(20, 8), 12, "below: becomes the bottom row");
        let mut t = RowScroll::default();
        t.reveal(9, 20, 8);
        assert_eq!(t.top(20, 8), 2);
    }

    #[test]
    fn a_bottom_anchored_list_stays_on_its_newest_row_as_rows_arrive() {
        let s = RowScroll::bottom();
        assert_eq!(s.top(20, 8), 12);
        assert_eq!(s.top(21, 8), 13, "a new row: still showing the newest");
    }

    #[test]
    fn only_whole_rows_fit() {
        assert_eq!(visible_rows(20, 8, 1000.0, 22.0), 8, "capped");
        assert_eq!(visible_rows(20, 8, 100.0, 22.0), 4, "100/22 = 4 whole rows, not 4.5");
        assert_eq!(visible_rows(3, 8, 1000.0, 22.0), 3);
        assert_eq!(visible_rows(3, 8, 5.0, 22.0), 1, "at least one row");
        assert_eq!(visible_rows(0, 8, 100.0, 22.0), 0);
    }
}
