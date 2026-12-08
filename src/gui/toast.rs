//! Bottom-right toast stack — the app's FIRST toast surface (ssh-drop #26),
//! deliberately sized for #26 plus the #25 attention-toast seam and nothing
//! else (spec §5). Doctrine: zero strokes (SURFACE fill + shadow carry the
//! depth), fades ≤120ms, auto-dismiss pauses while hovered, and the stack
//! NEVER steals focus — no focusable widgets, just painter glyphs and
//! invisible interact rects (the blocks-toolbar pattern; an egui Area takes
//! no keyboard focus by itself).
//!
//! Ownership split: `Toasts` is pure bookkeeping (push/update/dismiss/tick —
//! unit-tested without a Context); `show` renders and returns the one action
//! a click requested, which the App dispatches (§5.1).

use std::time::{Duration, Instant};

use egui::{
    Align2, Color32, CornerRadius, Id, Margin, Pos2, Rect, RichText, Sense, Shape, Stroke, Vec2,
};

// The app tokens themselves (a child module sees mod.rs's private consts):
// the local copies this file kept had already drifted once a token moved.
use super::{ACCENT, DANGER, SUCCESS, SURFACE, SURFACE_3, TEXT, TEXT_MUTED, TEXT_SECONDARY};

/// At most this many toasts are visible (non-fading); pushing past the cap
/// evicts the oldest non-Progress toast first (§5.1) — a Progress toast is a
/// live upload's only cancel affordance, so it survives longest.
const CAP: usize = 4;
const WIDTH: f32 = 340.0;
/// Detail lines shown at most; past it the rest folds into "+N more" (a
/// 30-folder drop refusal no longer grows a toast taller than the window).
const MAX_DETAIL: usize = 6;
const GAP: f32 = 8.0;
/// Inset from the anchor's bottom edge (the composer strip's top).
const MARGIN: f32 = 12.0;
/// Inset from the anchor's right edge: clear of the terminal's scrollbar
/// pointer lane (`term_view::PAD_R` + its 10px grid-side slack) with 6px to
/// spare — the stack used to sit ON the scrollbar thumb.
const MARGIN_R: f32 = super::term_view::PAD_R + SCROLL_SLACK + 6.0;
/// `term_view::in_scrollbar_lane`'s grid-side slack.
const SCROLL_SLACK: f32 = 10.0;
const FADE: f32 = 0.12;
/// Stack reflow: when a toast arrives or leaves, the others glide to their
/// new slots over this long instead of jumping a whole toast height.
const SLIDE: f32 = 0.16;
/// A new toast rises this far into its slot while it fades in.
const RISE: f32 = 8.0;
/// The ✕ hit/hover target (its glyph is 7px; the target is finger-sized).
const X_HIT: f32 = 20.0;

pub type ToastId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Sticky (ttl None), spinner glyph, ✕ = its action (cancel).
    Progress,
    Error,
    Info,
    /// A finished action that worked (green dot): the app's "ok" colour,
    /// never the ACCENT that means working/neutral.
    Success,
}

/// The leading dot colour of a non-Progress toast.
fn dot_color(kind: ToastKind) -> Color32 {
    match kind {
        ToastKind::Error => DANGER,
        ToastKind::Success => SUCCESS,
        ToastKind::Info | ToastKind::Progress => ACCENT,
    }
}

/// Returned from `show()`; the consumer dispatches (§5.1). One variant
/// today; the deferred #25 attention toast adds its focus-terminal action
/// here when it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastAction {
    /// #26: cancel the upload job.
    CancelUpload(u64),
}

pub struct Toast {
    pub kind: ToastKind,
    /// 13px TEXT, single line, ellipsized by the renderer.
    pub title: String,
    /// 12px TEXT_SECONDARY lines (per-file rows).
    pub detail: Vec<String>,
    /// None = sticky (Progress); Some = auto-dismiss after this long.
    pub ttl: Option<Duration>,
    /// Progress: ✕ triggers it. Info: a body click triggers it.
    pub action: Option<ToastAction>,
}

struct Item {
    id: ToastId,
    t: Toast,
    /// Auto-dismiss budget left; counts down only in un-hovered frames
    /// (hover-to-hold). None = sticky.
    remaining: Option<Duration>,
    /// Fade-out in progress (dismissed/expired/evicted); the item is removed
    /// once the fade lands at zero.
    closing: bool,
    /// The fade-in animation was seeded at 0 on the first rendered frame
    /// (egui initializes an unseen animate id AT the target — without the
    /// seed a new toast would pop in rather than fade).
    seeded: bool,
    /// Pushed or morphed since the last rendered frame: its countdown
    /// starts once it has been on screen.
    fresh: bool,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Item>,
    next_id: ToastId,
    last_tick: Option<Instant>,
    /// The toast the pointer rested on last frame (render-time observation;
    /// one frame of hover-pause lag is imperceptible).
    hovered: Option<ToastId>,
}

impl Toasts {
    /// Tests: each live toast's title and detail lines, oldest first.
    #[cfg(test)]
    pub(crate) fn texts(&self) -> Vec<(String, Vec<String>)> {
        self.items.iter().map(|i| (i.t.title.clone(), i.t.detail.clone())).collect()
    }

    pub fn push(&mut self, t: Toast) -> ToastId {
        while self.items.iter().filter(|i| !i.closing).count() >= CAP {
            let victim = self
                .items
                .iter()
                .find(|i| !i.closing && i.t.kind != ToastKind::Progress)
                .map(|i| i.id)
                .or_else(|| self.items.iter().find(|i| !i.closing).map(|i| i.id));
            match victim {
                Some(v) => self.dismiss(v),
                None => break,
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        let remaining = t.ttl;
        self.items.push(Item {
            id,
            t,
            remaining,
            closing: false,
            seeded: false,
            fresh: true,
        });
        id
    }

    /// Morph a toast in place (Progress → Error/Info verdicts, queued-title
    /// swap). Re-seeds the auto-dismiss countdown from the new ttl. No-op on
    /// an unknown/dismissed id.
    pub fn update(&mut self, id: ToastId, f: impl FnOnce(&mut Toast)) {
        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
            f(&mut it.t);
            it.remaining = it.t.ttl;
            it.fresh = true;
        }
    }

    pub fn dismiss(&mut self, id: ToastId) {
        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
            it.closing = true;
        }
    }

    /// Pure countdown bookkeeping: `dt` elapses on every non-hovered,
    /// non-closing toast with a ttl; returns the ids that just expired
    /// (marked closing). Unit-tested without a Context.
    fn tick(&mut self, dt: Duration, hovered: Option<ToastId>) -> Vec<ToastId> {
        let mut expired = Vec::new();
        for it in &mut self.items {
            // A toast not yet shown since it was pushed or morphed spends
            // none of its budget: the first `dt` after a long unpainted
            // stretch (window minimized while an upload ran) would
            // otherwise expire a fresh failure verdict before its first
            // frame.
            if it.closing || it.fresh || hovered == Some(it.id) {
                continue;
            }
            if let Some(rem) = &mut it.remaining {
                *rem = rem.saturating_sub(dt);
                if rem.is_zero() {
                    it.closing = true;
                    expired.push(it.id);
                }
            }
        }
        expired
    }

    /// Render the stack bottom-right inside `anchor` (already lifted over the
    /// composer strip by the caller) and return the one action a click
    /// requested. `interactive: false` (a modal is open) renders but ignores
    /// the pointer — belt on top of egui's own modal-layer blocking.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        anchor: Rect,
        interactive: bool,
    ) -> Option<ToastAction> {
        if self.items.is_empty() {
            self.last_tick = None;
            self.hovered = None;
            return None;
        }
        let now = Instant::now();
        let dt = self.last_tick.map(|t| now - t).unwrap_or_default();
        self.last_tick = Some(now);
        let hovered_last = self.hovered.take();
        let _ = self.tick(dt, hovered_last);

        let width = WIDTH.min(anchor.width() - MARGIN - MARGIN_R);
        if width < 120.0 {
            return None;
        }
        let right = anchor.max.x - MARGIN_R;
        let mut bottom = anchor.max.y - MARGIN;
        let mut action = None;
        let mut gone: Vec<ToastId> = Vec::new();

        // Newest sits nearest the corner; older toasts stack upward.
        for it in self.items.iter_mut().rev() {
            let anim_id = Id::new(("toast-fade", it.id));
            if !it.seeded {
                // Force the animation to start from 0 so the first frames
                // fade in instead of popping.
                ctx.animate_bool_with_time(anim_id, false, 0.0);
                it.seeded = true;
            }
            let alpha = ctx.animate_bool_with_time(anim_id, !it.closing, FADE);
            if it.closing && alpha <= 0.0 {
                gone.push(it.id);
                continue;
            }
            // The slot glides (an unseen id starts AT its target, so a new
            // toast lands in place; only later reflows animate), and a new
            // toast rises the last few px into it as it fades in.
            let slot = ctx.animate_value_with_time(Id::new(("toast-y", it.id)), bottom, SLIDE);
            let rise = if it.closing { 0.0 } else { (1.0 - alpha) * RISE };

            // (frame rect, hovered, ✕ clicked, body clicked) — interaction
            // happens INSIDE the area on its own layer, so egui's modal-layer
            // blocking applies and nothing here can take keyboard focus.
            let tid = it.id;
            let kind = it.t.kind;
            let title = it.t.title.clone();
            let detail = it.t.detail.clone();
            let closing = it.closing;
            let has_action = it.t.action.is_some();
            let sticky = it.t.ttl.is_none();
            it.fresh = false;
            let aresp = egui::Area::new(Id::new(("toast", it.id)))
                .order(egui::Order::Foreground)
                .pivot(Align2::RIGHT_BOTTOM)
                .fixed_pos(Pos2::new(right, slot + rise))
                .show(ctx, |ui| {
                    ui.multiply_opacity(alpha);
                    let fr = egui::Frame::new()
                        .fill(SURFACE)
                        .corner_radius(CornerRadius::same(10))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 6],
                            blur: 28,
                            spread: 0,
                            color: Color32::from_black_alpha(150),
                        })
                        .inner_margin(Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(width - 24.0);
                            ui.horizontal_top(|ui| {
                                // Leading glyph, painter-drawn (D35): signal,
                                // not decoration.
                                let (grect, _) = ui
                                    .allocate_exact_size(Vec2::new(16.0, 18.0), Sense::hover());
                                let c = grect.center();
                                let p = ui.painter();
                                match kind {
                                    ToastKind::Progress => {
                                        let t = ui.input(|i| i.time);
                                        spinner(p, c, 5.0, t, ACCENT);
                                    }
                                    k => {
                                        p.circle_filled(c, 3.0, dot_color(k));
                                    }
                                }
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    // Reserve the ✕ zone so the ghost never
                                    // sits over glyphs.
                                    ui.set_width(width - 24.0 - 16.0 - 18.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&title).size(13.0).color(TEXT),
                                        )
                                        .truncate(),
                                    );
                                    // Detail lines WRAP: they carry the
                                    // fix ("set up a key…", "accept the
                                    // host key…"), which an ellipsis cut
                                    // off. A long list is capped.
                                    let (lines, more) = detail_rows(&detail);
                                    for d in lines {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(d)
                                                    .size(12.0)
                                                    .color(TEXT_SECONDARY),
                                            )
                                            .wrap(),
                                        );
                                    }
                                    if more > 0 {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("+{more} more"))
                                                    .size(12.0)
                                                    .color(TEXT_MUTED),
                                            )
                                            .truncate(),
                                        );
                                    }
                                });
                            });
                        });
                    let frect = fr.response.rect;
                    let mut hovered_now = false;
                    let mut x_clicked = false;
                    let mut body_clicked = false;
                    if interactive && !closing {
                        let body = ui.interact(
                            frect,
                            Id::new(("toast-hit", tid)),
                            Sense::click(),
                        );
                        // Whole-card hover (also while the pointer is on
                        // the ✕, which sits above the body): holds the
                        // countdown and keeps the ✕ shown.
                        hovered_now = ui.rect_contains_pointer(frect);
                        // The ✕ centres on the title row (10px top margin
                        // + the 18px glyph row), not above it.
                        let xc = Pos2::new(frect.max.x - 14.0, frect.min.y + 19.0);
                        let xrect = Rect::from_center_size(xc, Vec2::splat(X_HIT));
                        let x = ui.interact(xrect, Id::new(("toast-x", tid)), Sense::click());
                        // Ghost ✕, hover-revealed at the one hover rate:
                        // dismiss (Error/Info) or the Progress action
                        // (cancel, said in its tooltip).
                        let hover = ui.ctx().animate_bool_with_time(
                            Id::new(("toast-x-fade", tid)),
                            hovered_now,
                            FADE,
                        );
                        let shown = close_glyph_alpha(sticky, hover);
                        if shown > 0.0 {
                            let p = ui.painter();
                            if x.hovered() {
                                p.circle_filled(xc, X_HIT / 2.0 - 1.0, SURFACE_3);
                            }
                            let col = if x.hovered() { TEXT } else { TEXT_MUTED };
                            close_glyph(p, xc, 3.5, col.gamma_multiply(shown));
                        }
                        let x = x.on_hover_cursor(egui::CursorIcon::PointingHand);
                        // A Progress toast already cancelling (action None)
                        // is only dismissed by its ✕ — no "Cancel" promise.
                        let x = if kind == ToastKind::Progress && has_action {
                            x.on_hover_text("Cancel upload")
                        } else {
                            x
                        };
                        x_clicked = x.clicked();
                        body_clicked = body.clicked();
                        if matches!(kind, ToastKind::Info | ToastKind::Success) && has_action && body.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                    }
                    (frect, hovered_now, x_clicked, body_clicked)
                });
            let (frect, hovered_now, x_clicked, body_clicked) = aresp.inner;

            if hovered_now {
                self.hovered = Some(it.id);
            }
            if x_clicked {
                match (it.t.kind, it.t.action) {
                    (ToastKind::Progress, Some(a)) => action = Some(a),
                    _ => it.closing = true,
                }
            } else if body_clicked && matches!(it.t.kind, ToastKind::Info | ToastKind::Success) {
                if let Some(a) = it.t.action {
                    action = Some(a);
                    it.closing = true;
                }
            }

            // Stack from the slot TARGET, not the gliding rect: the targets
            // stay exact while the shown positions catch up.
            bottom -= frect.height() + GAP;
            if bottom < anchor.min.y + 40.0 {
                break; // never stack past the top of the central area
            }
        }

        if !gone.is_empty() {
            self.items.retain(|i| !gone.contains(&i.id));
        }

        // Wakeups: a spinner turns at ~30fps (the lifecycle card's spinner
        // cadence; at 10fps it stepped ~14° a frame and visibly stuttered);
        // ttl expiries need a frame at the deadline (fades and glides
        // self-schedule via ctx.animate_*).
        if self
            .items
            .iter()
            .any(|i| !i.closing && i.t.kind == ToastKind::Progress)
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if let Some(min) = self
            .items
            .iter()
            .filter(|i| !i.closing)
            .filter_map(|i| i.remaining)
            .min()
        {
            ctx.request_repaint_after(min + Duration::from_millis(10));
        }
        action
    }
}

/// The ✕'s strength at card-hover amount `hover`. A timed toast keeps it
/// hover-only (S5: it leaves on its own); a STICKY one (no ttl — a live
/// upload's cancel, a failure that waits for you) shows it quietly at rest:
/// its only way out must not hide.
fn close_glyph_alpha(sticky: bool, hover: f32) -> f32 {
    if sticky { hover.max(0.45) } else { hover }
}

/// The detail lines a toast shows and how many fold into "+N more": all of
/// them up to `MAX_DETAIL`, else the first `MAX_DETAIL - 1` plus the fold
/// (the fold takes the last row, so the toast never exceeds the cap).
fn detail_rows(detail: &[String]) -> (&[String], usize) {
    if detail.len() <= MAX_DETAIL {
        (detail, 0)
    } else {
        let shown = MAX_DETAIL - 1;
        (&detail[..shown], detail.len() - shown)
    }
}

/// 12px indeterminate arc spinner: ~¾ turn, rotating with wall time.
/// pub(crate): the composer's `reconnecting…` lane reuses it.
pub(crate) fn spinner(p: &egui::Painter, center: Pos2, r: f32, time: f64, color: Color32) {
    const N: usize = 20;
    let start = (time * 2.4) % std::f64::consts::TAU;
    let sweep = 0.72 * std::f64::consts::TAU;
    let pts: Vec<Pos2> = (0..=N)
        .map(|i| {
            let a = start + sweep * (i as f64 / N as f64);
            center + Vec2::new(a.cos() as f32, a.sin() as f32) * r
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(2.0, color)));
}

fn close_glyph(p: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let s = Stroke::new(1.4, color);
    p.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], s);
    p.line_segment([c + Vec2::new(-r, r), c + Vec2::new(r, -r)], s);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(kind: ToastKind, ttl: Option<Duration>) -> Toast {
        Toast {
            kind,
            title: "t".into(),
            detail: vec![],
            ttl,
            action: None,
        }
    }

    fn visible(ts: &Toasts) -> Vec<ToastId> {
        ts.items.iter().filter(|i| !i.closing).map(|i| i.id).collect()
    }

    /// What a rendered frame does to the bookkeeping: every toast has now
    /// been on screen.
    fn shown(ts: &mut Toasts) {
        for it in &mut ts.items {
            it.fresh = false;
        }
    }

    /// A toast pushed (or morphed) during a long unpainted stretch spends
    /// none of that stretch: its countdown starts once it has been shown.
    #[test]
    fn unshown_toast_keeps_its_budget() {
        let mut ts = Toasts::default();
        let p = ts.push(toast(ToastKind::Progress, None));
        shown(&mut ts);
        // The upload fails while the window is minimized...
        ts.update(p, |t| {
            t.kind = ToastKind::Error;
            t.ttl = Some(Duration::from_secs(8));
        });
        let e = ts.push(toast(ToastKind::Error, Some(Duration::from_secs(8))));
        // ...and the first frame back carries a ten-minute dt.
        assert!(ts.tick(Duration::from_secs(600), None).is_empty());
        assert_eq!(ts.items[0].remaining, Some(Duration::from_secs(8)));
        assert_eq!(ts.items[1].remaining, Some(Duration::from_secs(8)));
        shown(&mut ts);
        assert_eq!(ts.tick(Duration::from_secs(9), None), vec![p, e]);
    }

    /// Detail rows: all of them up to the cap; past it the last row is the
    /// "+N more" fold, so a toast never shows more than MAX_DETAIL rows.
    #[test]
    fn detail_rows_fold_past_the_cap() {
        let d = |n: usize| (0..n).map(|i| format!("f{i}")).collect::<Vec<_>>();
        let six = d(MAX_DETAIL);
        assert_eq!(detail_rows(&six), (&six[..], 0));
        let thirty = d(30);
        let (rows, more) = detail_rows(&thirty);
        assert_eq!(rows.len() + 1, MAX_DETAIL);
        assert_eq!(more, 30 - (MAX_DETAIL - 1));
        assert_eq!(rows[0], "f0");
    }

    /// §5.1 cap: pushing past 4 evicts the oldest non-Progress first; an
    /// all-Progress stack falls back to the oldest Progress.
    #[test]
    fn eviction_cap_prefers_non_progress() {
        let mut ts = Toasts::default();
        let p1 = ts.push(toast(ToastKind::Progress, None));
        let e1 = ts.push(toast(ToastKind::Error, Some(Duration::from_secs(8))));
        let e2 = ts.push(toast(ToastKind::Error, Some(Duration::from_secs(8))));
        let p2 = ts.push(toast(ToastKind::Progress, None));
        let e3 = ts.push(toast(ToastKind::Error, Some(Duration::from_secs(8))));
        // e1 (oldest non-Progress) was evicted, both Progress survive.
        assert_eq!(visible(&ts), vec![p1, e2, p2, e3]);
        assert!(ts.items.iter().any(|i| i.id == e1 && i.closing));

        let mut ts = Toasts::default();
        let ps: Vec<_> = (0..4)
            .map(|_| ts.push(toast(ToastKind::Progress, None)))
            .collect();
        let p5 = ts.push(toast(ToastKind::Progress, None));
        assert_eq!(visible(&ts), vec![ps[1], ps[2], ps[3], p5]);
    }

    /// Hover pauses the countdown; un-hovered time elapses it; expiry marks
    /// closing exactly once.
    #[test]
    fn ttl_pause_math() {
        let mut ts = Toasts::default();
        let id = ts.push(toast(ToastKind::Info, Some(Duration::from_secs(5))));
        shown(&mut ts);
        assert!(ts.tick(Duration::from_secs(2), None).is_empty());
        assert_eq!(ts.items[0].remaining, Some(Duration::from_secs(3)));
        // Hovered frames hold the budget.
        assert!(ts.tick(Duration::from_secs(60), Some(id)).is_empty());
        assert_eq!(ts.items[0].remaining, Some(Duration::from_secs(3)));
        let expired = ts.tick(Duration::from_secs(4), None);
        assert_eq!(expired, vec![id]);
        assert!(ts.items[0].closing);
        // Already-closing items never re-expire.
        assert!(ts.tick(Duration::from_secs(4), None).is_empty());
    }

    /// Headless frames of the stack: (toasts, pointer) -> the action, if any.
    fn frame(ctx: &egui::Context, ts: &mut Toasts, pointer: Option<Pos2>, click: bool) -> Option<ToastAction> {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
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
        let raw = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let mut action = None;
        let _ = ctx.run_ui(raw, |ui| action = ts.show(ui.ctx(), screen, true));
        action
    }

    /// The ✕ is its own (topmost) target now: resting the pointer on it
    /// still counts as hovering the toast (the countdown holds), and a
    /// click on it is the Progress action, never a body click.
    #[test]
    fn close_target_holds_hover_and_cancels_progress() {
        let ctx = egui::Context::default();
        let mut ts = Toasts::default();
        let mut t = toast(ToastKind::Progress, None);
        t.action = Some(ToastAction::CancelUpload(7));
        let id = ts.push(t);
        for _ in 0..3 {
            frame(&ctx, &mut ts, None, false);
        }
        let r = ctx.memory(|m| m.area_rect(Id::new(("toast", id)))).expect("toast laid out");
        let xc = Pos2::new(r.max.x - 14.0, r.min.y + 19.0);
        for _ in 0..2 {
            frame(&ctx, &mut ts, Some(xc), false);
        }
        assert_eq!(ts.hovered, Some(id), "pointer on the ✕ is a hover of the toast");
        let mut got = None;
        for click in [true, false] {
            got = got.or(frame(&ctx, &mut ts, Some(xc), click));
        }
        assert_eq!(got, Some(ToastAction::CancelUpload(7)));
        assert!(!ts.items[0].closing, "cancel is the consumer's call, not a dismiss");
    }

    /// The stack keeps clear of the terminal's scrollbar lane (it sat ON
    /// the thumb, at the anchor's edge minus 12px).
    #[test]
    fn stack_clears_the_scrollbar_lane() {
        let ctx = egui::Context::default();
        let mut ts = Toasts::default();
        let id = ts.push(toast(ToastKind::Info, Some(Duration::from_secs(60))));
        for _ in 0..3 {
            frame(&ctx, &mut ts, None, false);
        }
        let r = ctx.memory(|m| m.area_rect(Id::new(("toast", id)))).expect("toast laid out");
        let lane = 800.0 - super::super::term_view::PAD_R;
        assert!(r.max.x <= lane - SCROLL_SLACK - 6.0 + 0.5, "toast right edge {} vs scrollbar lane {lane}", r.max.x);
    }

    /// A sticky toast's ✕ is visible at rest; a timed toast's only on hover.
    #[test]
    fn sticky_toast_close_shows_at_rest() {
        assert!(close_glyph_alpha(true, 0.0) > 0.3);
        assert_eq!(close_glyph_alpha(false, 0.0), 0.0);
        assert_eq!(close_glyph_alpha(true, 1.0), 1.0);
    }

    /// A finished action that worked is green, not the working/neutral
    /// ACCENT (the "Uploaded" toast showed a purple dot).
    #[test]
    fn success_is_green() {
        assert_eq!(dot_color(ToastKind::Success), SUCCESS);
        assert_eq!(dot_color(ToastKind::Error), DANGER);
        assert_eq!(dot_color(ToastKind::Info), ACCENT);
        assert_ne!(dot_color(ToastKind::Success), dot_color(ToastKind::Info));
    }

    /// Error/Info ✕ dismisses (fades out); the stack drops it once faded.
    #[test]
    fn close_target_dismisses_info() {
        let ctx = egui::Context::default();
        let mut ts = Toasts::default();
        let id = ts.push(toast(ToastKind::Info, Some(Duration::from_secs(60))));
        for _ in 0..3 {
            frame(&ctx, &mut ts, None, false);
        }
        let r = ctx.memory(|m| m.area_rect(Id::new(("toast", id)))).expect("toast laid out");
        let xc = Pos2::new(r.max.x - 14.0, r.min.y + 19.0);
        frame(&ctx, &mut ts, Some(xc), false);
        assert_eq!(frame(&ctx, &mut ts, Some(xc), true), None);
        assert!(ts.items[0].closing);
    }

    /// Sticky Progress never counts down; a morph to Error re-seeds the
    /// countdown from the new ttl; dismiss marks closing.
    #[test]
    fn update_morph_and_dismiss() {
        let mut ts = Toasts::default();
        let id = ts.push(toast(ToastKind::Progress, None));
        assert!(ts.tick(Duration::from_secs(3600), None).is_empty());
        ts.update(id, |t| {
            t.kind = ToastKind::Error;
            t.title = "failed".into();
            t.ttl = Some(Duration::from_secs(8));
        });
        assert_eq!(ts.items[0].remaining, Some(Duration::from_secs(8)));
        assert_eq!(ts.items[0].t.title, "failed");
        ts.update(999, |t| t.title = "never".into()); // unknown id no-ops
        ts.dismiss(id);
        assert!(ts.items[0].closing);
    }
}
