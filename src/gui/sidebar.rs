//! Sidebar: rail, footer, tree, folder and terminal rows. Zero-behavior
//! split from gui/mod.rs.

use super::*;
use super::attention::{paint_state_dot, TermState};

/// Pinned collapse/expand duration. Eased (cubic-out — most of the travel up
/// front, a soft landing) rather than the old 150ms linear crawl.
const SIDEBAR_ANIM: f32 = 0.18;

/// The sidebar panel's animated width. ONE function, so the titlebar (which
/// paints first and slides the terminal name with it) and the panel itself
/// read the same value on the same frame.
pub(super) fn sidebar_panel_width(ctx: &egui::Context, collapsed: bool) -> f32 {
    let k = ctx.animate_bool_with_time_and_easing(
        Id::new("sidebar-open"),
        !collapsed,
        SIDEBAR_ANIM,
        egui::emath::easing::cubic_out,
    );
    rail_peek::RAIL_W + (rail_peek::PANEL_W - rail_peek::RAIL_W) * k
}

/// The width the panel is animating toward: the rail, or the pinned tree.
pub(super) fn sidebar_target_width(collapsed: bool) -> f32 {
    if collapsed {
        rail_peek::RAIL_W
    } else {
        rail_peek::PANEL_W
    }
}

/// True while the panel is still animating its collapse/expand (the
/// central panel — and so the terminal grid — is changing width every
/// frame). Lets a consumer (e.g. a PTY resize) wait the animation out
/// instead of resizing through it. Same id and parameters as
/// `sidebar_panel_width`, so asking never perturbs the animation.
pub(super) fn sidebar_settling(ctx: &egui::Context, collapsed: bool) -> bool {
    (sidebar_panel_width(ctx, collapsed) - sidebar_target_width(collapsed)).abs() > 0.01
}

/// Jump the panel straight to full width (pinning from an open flyout).
fn snap_sidebar_open(ctx: &egui::Context) {
    ctx.animate_bool_with_time(Id::new("sidebar-open"), true, 0.0);
}

/// The pinned panel's (and the flyout's) inset. The right inset is 2 rather
/// than 8: the 6px it gives up becomes the scroll gutter (`SCROLL_GUTTER`),
/// so rows keep their exact 224px span while the floating scrollbar runs
/// beside them instead of over their right-edge ✕ / count / burst pill.
const TREE_MARGIN: Margin = Margin { left: 8, right: 2, top: 8, bottom: 8 };
/// The footer's inset inside that: its right edge lands where it always
/// did (panel edge − 8 − 2).
const FOOTER_MARGIN: Margin = Margin { left: 2, right: 8, top: 4, bottom: 2 };
/// Width the tree's rows leave free at the right of the scroll viewport.
const SCROLL_GUTTER: f32 = (TREE_MARGIN.left - TREE_MARGIN.right) as f32;
/// egui temp-data keys: the flyout's last scroll offset, and the one-shot
/// carry of it into the pinned panel when the user pins from the flyout.
const PEEK_SCROLL_Y: &str = "sidebar-peek-scroll-y";
const SCROLL_CARRY: &str = "sidebar-scroll-carry";

/// The footer row's height (both footers): the daemon dot is centred in it.
const FOOTER_ROW_H: f32 = 24.0;
/// The rail footer's bottom inset, chosen so its daemon dot sits on the
/// expanded footer's line: rail margin 4 + 6 + 24/2 = 8 + 2 + 24/2 = 22pt
/// above the window's bottom edge (`rail_footer_dot_shares_the_footer_line`).
const RAIL_FOOTER_BOTTOM: i8 = 6;
/// The rail's body margin (`Margin::same(4)` on the railed panel frame).
const RAIL_MARGIN: i8 = 4;
/// Rail monogram tile: a faint lift of the row's fill (a surface, not a line).
const MONO_TILE: Color32 = Color32::from_rgba_premultiplied(12, 12, 15, 12);
/// The selected row's accent bar clears the fill's 6px corners by this much
/// top and bottom (the rail's proportion).
const SEL_BAR_INSET: f32 = 6.0;
/// Rail status badge core radius.
const RAIL_BADGE_R: f32 = 3.0;

/// Fixed slot for the footer's "13px" label: holds the widest value
/// ("28px" at 11px) so the stepper never reflows as the number changes.
const FONT_SLOT_W: f32 = 28.0;

/// Folder chevron quarter-turn (collapsed → open). A touch slower than the
/// hover fade so the turn reads as motion, not a swap.
const CHEVRON_T: f32 = 0.15;

/// Gap kept between a row's name and whatever sits right of it (count,
/// badge, hover cluster).
const NAME_GAP: f32 = 6.0;

/// The folder chevron's three points around `c`: pointing right at
/// `open_t == 0` (folded), turned a quarter clockwise to point down at
/// `open_t == 1` (open) — the exact glyphs the static chevron drew.
pub(super) fn chevron_points(c: Pos2, open_t: f32) -> [Pos2; 3] {
    let (s, k) = (open_t.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2).sin_cos();
    [(-2.0f32, -4.0f32), (3.0, 0.0), (-2.0, 4.0)]
        .map(|(x, y)| c + Vec2::new(x * k - y * s, x * s + y * k))
}

/// What a COLLAPSED folder row carries for the members it hides. Signals
/// stay visible (doctrine 3): a terminal waiting on the user, or holding
/// unread output, must not vanish because its folder is folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FolderSignal {
    None,
    Unread,
    NeedsYou,
}

/// NeedsYou outranks unread; an open folder shows its members' own
/// signals, so the folder row stays quiet.
pub(super) fn folder_signal(collapsed: bool, any_needs_you: bool, any_unread: bool) -> FolderSignal {
    if !collapsed {
        FolderSignal::None
    } else if any_needs_you {
        FolderSignal::NeedsYou
    } else if any_unread {
        FolderSignal::Unread
    } else {
        FolderSignal::None
    }
}

impl App {
    pub(super) fn sidebar(&mut self, root: &mut egui::Ui) {
        // Animated collapse: full tree at 240px, slim status-dot rail at 44px.
        let railed = self.prefs.sidebar_collapsed;
        let width = sidebar_panel_width(root.ctx(), railed);
        // Boundary treatment (user: "we need divider for sidebar … line or
        // color shift"): the sidebar surface is LIFTED a step above the
        // terminal area's BG so the boundary reads as two surfaces meeting.
        let fill = BG_SIDEBAR_LIFT;

        // Hover peek (railed only). Stepped BEFORE the rail paints: the
        // rail's tooltips and its drag reset depend on whether the flyout is
        // up. The rail rect is exactly where Panel::left puts the panel (the
        // parent's available rect, left edge, `width` wide).
        let avail = root.available_rect_before_wrap();
        let rail_rect = Rect::from_min_size(avail.min, Vec2::new(width, avail.height()));
        let peek = self.rail_peek_step(root.ctx(), railed, rail_rect);
        // S5: the footer's controls (font size, density, settings, version,
        // a healthy daemon dot) are chrome — invisible at rest, faded in
        // while the pointer is on the sidebar (or rail). Signals (an update,
        // an unreachable daemon) show regardless.
        let chrome_t = {
            let ctx = root.ctx();
            let hot = ctx.pointer_hover_pos().is_some_and(|p| rail_rect.contains(p));
            ctx.animate_bool_with_time(Id::new("sidebar-footer-chrome"), hot, HOVER_T)
        };

        egui::Panel::left("sidebar")
            .resizable(false)
            .default_size(width)
            .min_size(width)
            .max_size(width)
            .frame(
                egui::Frame::new()
                    .fill(fill)
                    .inner_margin(if railed { Margin::same(RAIL_MARGIN) } else { TREE_MARGIN })
                    .stroke(Stroke::NONE),
            )
            .show(root, |ui| {
                if railed {
                    // Hand-off, not cross-fade: the rail's glyphs dissolve
                    // while the flyout's width grows and are gone where the
                    // tree's labels begin (rail_peek::RAIL_SPAN), so the
                    // rail's dots and the tree's rows never ghost over each
                    // other in this column.
                    let rail_hidden = peek.visible() && peek.rail_t <= 0.0;
                    // The rail accepts no drops (§5.5) and hosts no rows to
                    // drag from — collapse any in-flight drag. While the
                    // flyout is up the drag belongs to ITS tree (it holds
                    // the flyout open), so leave it alone then.
                    if !peek.visible() {
                        self.drag = None;
                        self.drop_rows.clear();
                    }
                    // Covered by the flyout: nothing of the rail can show or
                    // be hit — skip painting it (perf).
                    if rail_hidden {
                        return;
                    }
                    // The rail lives in its own RAIL_W column at the panel's
                    // left edge: while the panel animates down from 240px on
                    // collapse, the glyphs already sit where they land
                    // instead of sliding in from the middle of the panel.
                    let live = ui.max_rect();
                    let col = Rect::from_min_size(
                        live.min,
                        Vec2::new(rail_peek::RAIL_W - 8.0, live.height()),
                    );
                    let mut rail_ui = ui.new_child(
                        UiBuilder::new()
                            .max_rect(col)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    if peek.visible() {
                        rail_ui.multiply_opacity(peek.rail_t);
                    }
                    let ui = &mut rail_ui;
                    // Rail footer: settings over the daemon dot, centered.
                    // Its OWN panel id: it shared "sidebar-footer" with the
                    // expanded footer (a one-row strip half its height), so
                    // every collapse laid it out for a frame at the other
                    // footer's remembered size. The bottom inset puts the
                    // dot on the SAME line as the expanded footer's dot
                    // (22pt above the window's bottom edge) instead of 6pt
                    // lower, crowding the edge.
                    egui::Panel::bottom("sidebar-rail-footer")
                        .frame(egui::Frame::new().fill(fill).inner_margin(Margin {
                            left: 2,
                            right: 2,
                            top: 2,
                            bottom: RAIL_FOOTER_BOTTOM,
                        }))
                        .show(ui, |ui| {
                            // S5: settings is chrome (shown while the
                            // pointer is on the rail); the #34 update glyph
                            // (accent ↑, absent while idle) is a signal and
                            // always shows.
                            ui.with_layout(
                                Layout::top_down(Align::Center),
                                |ui| {
                                    self.rail_update_glyph(ui);
                                    ui.scope(|ui| {
                                        ui.multiply_opacity(chrome_t);
                                        if footer_glyph(ui, Icon::Sliders)
                                            .on_hover_text("Settings (Ctrl+,)")
                                            .clicked()
                                        {
                                            self.open_settings();
                                        }
                                    });
                                },
                            );
                            let (dr, dresp) = ui
                                .allocate_exact_size(Vec2::new(ui.available_width(), FOOTER_ROW_H), Sense::hover());
                            self.daemon_dot(ui, dr.center(), dresp, chrome_t);
                        });
                    // The header (+) stays put above the scrolling rows:
                    // with many terminals, scrolling the rail must not carry
                    // new-terminal out of view. (The pin lives in the
                    // titlebar's fixed toggle slot in every state — r3-09.)
                    ui.add_space(4.0);
                    self.sidebar_rail_header(ui);
                    // No scrollbar: a 36px column has no room for one beside
                    // its dots (it covered the unread ticks). The wheel still
                    // scrolls, and hovering opens the flyout, which has one.
                    let out = egui::ScrollArea::vertical()
                        .id_salt("sidebar-rail-scroll")
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_space(6.0);
                            self.sidebar_rail(ui, peek.visible());
                        });
                    paint_scroll_fades(ui.painter(), &out, fill);
                    return;
                }

                // The tree is laid out at the FULL pinned width on every
                // frame and clipped to the live panel — the flyout's own
                // technique. Expanding from the rail reveals the finished
                // tree as the panel grows, instead of squeezing rows and the
                // footer into a 44px-wide panel for the 180ms it animates.
                let live = ui.max_rect();
                let panel = Rect::from_min_max(
                    live.min - Vec2::new(TREE_MARGIN.left as f32, TREE_MARGIN.top as f32),
                    live.max + Vec2::new(TREE_MARGIN.right as f32, TREE_MARGIN.bottom as f32),
                );
                let full = Rect::from_min_max(
                    live.min,
                    Pos2::new(
                        live.min.x + rail_peek::PANEL_W
                            - (TREE_MARGIN.left + TREE_MARGIN.right) as f32,
                        live.max.y,
                    ),
                );
                let mut body = ui.new_child(
                    UiBuilder::new()
                        .max_rect(full)
                        .layout(Layout::top_down(Align::Min)),
                );
                body.set_clip_rect(ui.clip_rect().intersect(panel));

                // Whisper-quiet footer pinned to the bottom (V-B). The primary
                // actions (New terminal / folder / import) now live in the
                // titlebar strip, so the sidebar body is pure tree + footer.
                egui::Panel::bottom("sidebar-footer")
                    .frame(egui::Frame::new().fill(fill).inner_margin(FOOTER_MARGIN))
                    .show(&mut body, |ui| {
                        // #34 Axis 5: the quiet update row directly above the
                        // footer cluster — absent entirely while idle.
                        self.sidebar_update_row(ui);
                        self.sidebar_footer(ui, chrome_t);
                    });

                // Pinned from a scrolled flyout: start where the flyout was,
                // so pinning moves no pixel of the tree (once).
                let carry = ui
                    .ctx()
                    .data_mut(|d| d.remove_temp::<f32>(Id::new(SCROLL_CARRY)));
                let mut tree_scroll = egui::ScrollArea::vertical()
                    .id_salt("sidebar-tree-scroll")
                    .auto_shrink([false, false]);
                if let Some(y) = carry {
                    tree_scroll = tree_scroll.vertical_scroll_offset(y);
                }
                let out = tree_scroll.show(&mut body, |ui| {
                    // Rows stop short of the scroll gutter, so the floating
                    // scrollbar never lands on a row's ✕, count, or pill.
                    ui.set_max_width(ui.available_width() - SCROLL_GUTTER);
                    ui.add_space(4.0);
                    self.sidebar_tree(ui);
                    // Bug B: edge-band autoscroll keeps off-screen drop
                    // targets reachable while a drag is armed.
                    self.drag_autoscroll(ui);
                });
                paint_scroll_fades(body.painter(), &out, fill);
            });

        // The flyout: the pinned sidebar itself (same tree, rows, actions,
        // context menus, footer, same 240px footprint and insets), grown
        // out of the rail and floating OVER the terminal. Re-checked: a pin
        // clicked this frame hands over to the real panel instead.
        if self.prefs.sidebar_collapsed && peek.visible() {
            let ctx = root.ctx().clone();
            let mut pin = false;
            rail_peek::show_flyout(&ctx, rail_rect, &peek, fill, |ui| {
                let m = ui.max_rect();
                let inner = Rect::from_min_max(
                    m.min + Vec2::new(TREE_MARGIN.left as f32, TREE_MARGIN.top as f32),
                    m.max - Vec2::new(TREE_MARGIN.right as f32, TREE_MARGIN.bottom as f32),
                );
                let mut body = ui.new_child(
                    UiBuilder::new()
                        .max_rect(inner)
                        .layout(Layout::top_down(Align::Min)),
                );
                // Unfilled: the flyout/rail surface is already behind it,
                // and a fill here would blank the fading rail footer.
                egui::Panel::bottom("sidebar-peek-footer")
                    .frame(egui::Frame::new().inner_margin(FOOTER_MARGIN))
                    .show(&mut body, |ui| {
                        self.sidebar_update_row(ui);
                        // The flyout is up only while the pointer is on it
                        // (or something holds it): its footer is hovered.
                        self.sidebar_footer(ui, 1.0);
                    });
                let out = egui::ScrollArea::vertical()
                    .id_salt("sidebar-peek-scroll")
                    .auto_shrink([false, false])
                    .show(&mut body, |ui| {
                        ui.set_max_width(ui.available_width() - SCROLL_GUTTER);
                        ui.add_space(4.0);
                        self.sidebar_tree(ui);
                        self.drag_autoscroll(ui);
                        // The flyout's blank tail: a double-click there keeps
                        // the sidebar open (the titlebar toggle's slot is the
                        // primary way; this is the mouse already here).
                        let h = ui.available_height();
                        if h > 8.0 && self.drag.is_none() {
                            let (_, tail) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), h),
                                Sense::click(),
                            );
                            if tail.double_clicked() {
                                pin = true;
                            }
                        }
                    });
                paint_scroll_fades(body.painter(), &out, fill);
                ctx.data_mut(|d| d.insert_temp(Id::new(PEEK_SCROLL_Y), out.state.offset.y));
            });
            if pin {
                self.pin_sidebar_from_peek(&ctx);
            }
        }
    }

    /// Pin the sidebar open from the rail or the open flyout. From an open
    /// flyout the panel snaps straight to full width: the flyout already
    /// occupied exactly that footprint, so nothing visibly moves but the
    /// terminal's (now real) left edge.
    pub(super) fn pin_sidebar_from_peek(&mut self, ctx: &egui::Context) {
        self.prefs.sidebar_collapsed = false;
        self.save_prefs();
        if self.rail_peek.width_t() > 0.0 {
            snap_sidebar_open(ctx);
            // …and the tree opens scrolled exactly as the flyout was.
            if let Some(y) = ctx.data(|d| d.get_temp::<f32>(Id::new(PEEK_SCROLL_Y))) {
                ctx.data_mut(|d| d.insert_temp(Id::new(SCROLL_CARRY), y));
            }
        }
        self.rail_peek.dismiss();
    }

    /// The terminal the centre is showing: the selected one, in terminal
    /// view. Its sidebar row (and rail dot) wears the selection.
    fn shows_terminal(&self, id: Uuid) -> bool {
        matches!(self.central_view, CentralView::Terminal) && self.selected == Some(id)
    }

    /// The daemon status dot (footer and rail footer), centred at `c` over
    /// `resp`'s cell. Connected is success, and success stays quiet at rest
    /// (doctrine 3): a soft green that brightens under the pointer, instead
    /// of the brightest, most saturated pixel in the sidebar. Unreachable
    /// is a failure and stays full DANGER.
    /// S5: healthy is chrome, so it shows only with the rest of the footer
    /// (`chrome_t`); unreachable is a signal and always shows.
    fn daemon_dot(&self, ui: &egui::Ui, c: Pos2, resp: egui::Response, chrome_t: f32) {
        // r3-09: the one link-down truth (it also keeps the dot quiet
        // during the very first connect, and counts a half-open socket).
        let connected = !self.disconnected();
        let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
        let col = daemon_dot_colour(connected, t, chrome_t);
        if col.a() > 0 {
            ui.painter().circle_filled(c, 4.0, col);
        }
        resp.on_hover_text(if connected {
            "Connected to the Pulse service"
        } else {
            // r3-09's banner wording (`DOWN_LINE`): no "daemon".
            "Lost connection to the Pulse service \u{2014} reconnecting\u{2026}"
        });
    }

    /// One frame of the rail hover peek: gather pointer facts, step the pure
    /// state machine (`rail_peek`), schedule its frames. Pinned ⇒ inert.
    fn rail_peek_step(
        &mut self,
        ctx: &egui::Context,
        railed: bool,
        rail: Rect,
    ) -> rail_peek::PeekFrame {
        let (now, hover, any_down, any_pressed, origin, maximized, typed) = ctx.input(|i| {
            (
                i.time,
                i.pointer.hover_pos(),
                i.pointer.any_down(),
                i.pointer.any_pressed(),
                i.pointer.press_origin(),
                i.viewport().maximized.unwrap_or(false),
                i.events.iter().any(|e| {
                    matches!(e, egui::Event::Text(_) | egui::Event::Key { pressed: true, .. })
                }),
            )
        });
        let fly_zone = if self.rail_peek.width_t() > 0.0 {
            let shown = rail_peek::visible_rect(rail, self.rail_peek.width_t());
            Rect::from_min_max(
                shown.min,
                Pos2::new(shown.max.x + rail_peek::EDGE_SLOP, shown.max.y),
            )
        } else {
            Rect::NOTHING
        };
        let arm_zone = if maximized {
            rail
        } else {
            // Off the OS resize grips: the left edge and the bottom-left
            // corner (reaching for either crosses and stops on the rail).
            Rect::from_min_max(
                Pos2::new(rail.min.x + rail_peek::RESIZE_EDGE, rail.min.y),
                Pos2::new(rail.max.x, rail.max.y - rail_peek::RESIZE_EDGE),
            )
        };
        // r3-09: the titlebar's sidebar toggle (the one toggle, every
        // layout) is ON the peek: pinning from an open flyout must not start
        // folding it on mouse-down.
        let toggle = self.sidebar_toggle_rect.unwrap_or(Rect::NOTHING);
        let on_peek = |p: Pos2| rail.contains(p) || fly_zone.contains(p) || toggle.contains(p);
        let renaming_row = self
            .renaming
            .as_ref()
            .is_some_and(|r| r.host == RenameHost::Row);
        let mut input = rail_peek::PeekInput {
            now,
            pinned: !railed,
            // A modal owns the window: no sheet sliding out behind its
            // backdrop. Nor while the panel is still folding down from a
            // collapse: it is not a rail yet, and a peek would pop open
            // over a panel that is still moving.
            in_arm_zone: self.modal.is_none()
                && !sidebar_settling(ctx, railed)
                && hover.is_some_and(|p| arm_zone.contains(p)),
            in_rail: hover.is_some_and(|p| rail.contains(p)),
            in_flyout: hover.is_some_and(|p| fly_zone.contains(p)),
            beyond_footprint: hover.is_none_or(|p| p.x > rail.min.x + rail_peek::PANEL_W),
            hold: self.drag.is_some()
                || renaming_row
                || egui::Popup::is_any_open(ctx)
                // The update popover is an Area, not a Popup, and runs wider
                // than the flyout: reaching for its buttons must not fold
                // the sheet it was opened from.
                || self.update_popover.is_some()
                || (any_down && origin.is_some_and(on_peek)),
            pressed_outside: any_pressed && origin.is_some_and(|p| !on_peek(p)),
            buttons_down: any_down,
            typed,
        };
        if let Some(d) = rail_peek::diag_peek() {
            let on = match d {
                rail_peek::DiagPeek::Open => true,
                rail_peek::DiagPeek::Cycle => {
                    let half = rail_peek::DIAG_HALF;
                    let phase = now % (2.0 * half);
                    ctx.request_repaint_after(Duration::from_secs_f64(
                        half - phase % half + 0.001,
                    ));
                    phase < half
                }
            };
            input.in_arm_zone = on;
            input.in_rail = on;
            input.in_flyout = on && input.in_flyout;
            input.pressed_outside = false;
            input.typed = false;
        }
        let frame = self.rail_peek.step(input);
        if frame.animating {
            ctx.request_repaint();
        }
        if let Some(secs) = frame.wake_in {
            ctx.request_repaint_after(Duration::from_secs_f64(secs));
        }
        frame
    }

    /// Collapsed sidebar: one activity dot per terminal, folder groups separated
    /// by small gaps. Tooltip carries the name; click selects; the selected
    /// terminal gets a slim accent bar on the rail edge.
    pub(super) fn sidebar_rail_header(&mut self, ui: &mut egui::Ui) {
        // Rail header, one-column doctrine: everything centers on the same
        // vertical axis as the rail rows. The sidebar toggle is NOT here: it
        // keeps one fixed titlebar slot in every state (expanded, rail,
        // peek — r3-09), calling `pin_sidebar_from_peek` while railed.
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            // Rail + (§5.6): instant create pinned at the rail's top, above
            // the first dot. The launcher needs width, so the rail's + never
            // opens it — the tooltip carries the sticky-spawn preview
            // instead, built LAZILY inside on_hover_ui (r4 perf-gui M1: the
            // SpawnSpec clone + format! must not run on every painted rail
            // frame).
            let plus = footer_glyph(ui, Icon::Plus).on_hover_ui(|ui| {
                ui.label(format!(
                    "New terminal \u{2014} {}",
                    launcher::spawn_preview(&self.effective_last_spawn())
                ));
            });
            if plus.clicked() {
                self.instant_create(ui.ctx(), None);
            }
        });
    }

    /// The rail's dot rows (below the fixed header). `peek_up`: the flyout
    /// is open over the rail and names every row itself.
    pub(super) fn sidebar_rail(&mut self, ui: &mut egui::Ui, peek_up: bool) {
        let time = ui.input(|i| i.time);
        // r4 perf-gui M1: ride the state_gen-keyed row cache like the tree
        // (round-1 HIGH-1). `rows.iter()` (groups flattened, then loose) is
        // byte-identical to the old sorted_terminal_ids() order by
        // construction — same sort key `order` alone (D6), same
        // dangling-folder rule — without the per-frame folder clone-sort,
        // O(N²) meta finds, and per-row TerminalMeta deep clones.
        let rows = self.sidebar_rows_current();
        let monograms = assign_monograms(rows.iter().map(|t| t.name.as_str()));
        let mut prev_folder: Option<Option<Uuid>> = None;
        for (t, mono) in rows.iter().zip(monograms) {
            let id = t.id;
            // Gap between folder groups.
            if prev_folder.is_some() && prev_folder != Some(t.folder) {
                ui.add_space(10.0);
            }
            prev_folder = Some(t.folder);

            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let selected = self.shows_terminal(id);
            let hover_t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
            let sel_t = ui.ctx().animate_bool_with_time(resp.id.with("sel"), selected, HOVER_T);
            let painter = ui.painter();
            // The tree row's selection grammar at rail size: the soft
            // accent fill (over the hover fill, as in the tree) plus the
            // slim edge bar, fading in together.
            let hover_fill = OV_HOVER.gamma_multiply(hover_t);
            let sel_fill = ACCENT_SUBTLE.gamma_multiply(sel_t);
            if hover_t > 0.0 {
                painter.rect_filled(rect, CornerRadius::same(6), hover_fill);
            }
            if sel_t > 0.0 {
                painter.rect_filled(rect, CornerRadius::same(6), sel_fill);
                let bar = Rect::from_min_max(
                    Pos2::new(rect.min.x + 1.0, rect.min.y + 6.0),
                    Pos2::new(rect.min.x + 3.0, rect.max.y - 6.0),
                );
                painter.rect_filled(bar, CornerRadius::same(1), ACCENT.gamma_multiply(sel_t));
            }
            // Monogram + status badge: seven identical dots told nothing
            // apart without hovering. Each row now names itself (two
            // letters, distinct across the rail) and wears its S1 state as a
            // corner badge; idle — the normal state — wears none.
            let state = self.term_state(t);
            let row_bg = composite_over(composite_over(BG_SIDEBAR_LIFT, hover_fill), sel_fill);
            let dormant = matches!(state, TermState::Asleep | TermState::Exited | TermState::Disconnected);
            let tile = Rect::from_center_size(rect.center(), Vec2::new(26.0, 22.0));
            let tile_fill = composite_over(row_bg, MONO_TILE);
            painter.rect_filled(tile, CornerRadius::same(6), tile_fill);
            let mono_col = if selected {
                TEXT
            } else if dormant {
                TEXT_MUTED
            } else {
                lerp_col(TEXT_SECONDARY, TEXT, hover_t)
            };
            painter.text(tile.center(), Align2::CENTER_CENTER, &mono, semibold(11.0), mono_col);
            if state != TermState::Idle {
                // The badge sits on the tile's corner, cut out of it by a
                // ring of the row's own fill so it reads as a badge.
                let bc = Pos2::new(tile.max.x - 1.0, tile.max.y - 1.0);
                painter.circle_filled(bc, RAIL_BADGE_R + 2.0, row_bg);
                paint_state_dot(painter, bc, RAIL_BADGE_R, state, row_bg, time);
            }
            // Unread tick, the tile's top-right corner — amber beside an
            // amber NeedsYou badge (the burst pill's rule), never indigo.
            if self.unread.contains(&id) && !selected {
                let tick = if state == TermState::NeedsYou { ATTENTION } else { ACCENT };
                let tc = Pos2::new(tile.max.x - 1.0, tile.min.y + 1.0);
                painter.circle_filled(tc, 4.0, row_bg);
                painter.circle_filled(tc, 2.5, tick);
            }

            // The name tooltip yields to the flyout, which names every row
            // (a tooltip there would land on top of the flyout's own rows).
            let resp = if peek_up { resp } else { resp.on_hover_text(&t.name) };
            if resp.clicked() {
                self.select_terminal(id);
            }
        }
    }

    /// Bottom-of-sidebar status cluster (V-B): daemon dot, font steppers,
    /// density toggle, settings, version. 24px tall, muted 11px, no borders.
    /// `chrome_t` (S5): the controls' opacity — 0 at rest, 1 while the
    /// pointer is on the sidebar. They stay where they are (and clickable),
    /// so reaching for one never reflows the row under the pointer.
    pub(super) fn sidebar_footer(&mut self, ui: &mut egui::Ui, chrome_t: f32) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.set_height(FOOTER_ROW_H);

            // Daemon status dot (a signal when unreachable: full opacity).
            let (r, dot_resp) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
            self.daemon_dot(ui, r.center(), dot_resp, chrome_t);
            ui.multiply_opacity(chrome_t);

            // Font size stepper: ONE tight group (− 13px +), set apart from
            // the density toggle so the toggle no longer reads as a fourth
            // stepper button. The size sits in a fixed-width slot, so − and
            // + never shift under the pointer as 9px becomes 10px.
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if footer_glyph_enabled(ui, Icon::Minus, self.prefs.font_size > FONT_MIN)
                    .on_hover_text("Smaller font")
                    .clicked()
                {
                    self.font_step(-1.0);
                }
                let (slot, _) = ui.allocate_exact_size(Vec2::new(FONT_SLOT_W, 18.0), Sense::hover());
                ui.painter().text(
                    slot.center(),
                    Align2::CENTER_CENTER,
                    format!("{}px", self.prefs.font_size as i32),
                    FontId::proportional(11.0),
                    TEXT_MUTED,
                );
                if footer_glyph_enabled(ui, Icon::Plus, self.prefs.font_size < FONT_MAX)
                    .on_hover_text("Larger font")
                    .clicked()
                {
                    self.font_step(1.0);
                }
            });
            ui.add_space(4.0);

            // Density toggle.
            let dens_icon = if self.prefs.compact {
                Icon::DensityCompact
            } else {
                Icon::DensityComfortable
            };
            if footer_glyph(ui, dens_icon)
                .on_hover_text(if self.prefs.compact {
                    "Compact rows \u{2014} click for comfortable"
                } else {
                    "Comfortable rows \u{2014} click for compact"
                })
                .clicked()
            {
                self.prefs.compact = !self.prefs.compact;
                self.save_prefs();
            }

            // Version + settings glyph, right-aligned (first added =
            // rightmost; the glyph sits visually left of the version).
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                        .size(11.0)
                        .color(TEXT_FAINT),
                );
                if footer_glyph(ui, Icon::Sliders)
                    .on_hover_text("Settings (Ctrl+,)")
                    .clicked()
                {
                    self.open_settings();
                }
            });
        });
    }

    pub(super) fn sidebar_tree(&mut self, ui: &mut egui::Ui) {
        // Drag lifecycle first (§5.5): resolve Esc/release against LAST
        // frame's slot map, then rebuild it while painting this frame.
        self.drag_lifecycle(ui.ctx());
        self.drop_rows.clear();

        // Snapshot-generation-keyed rows (see build_sidebar_rows for the D6
        // ordering contract) — no per-frame clones or sorts.
        let rows = self.sidebar_rows_current();

        let folder_n = rows.folders.len();
        for (gi, folder) in rows.folders.iter().enumerate() {
            let terms = &rows.groups[gi];

            // SLEEP: presented member states drive the folder badge + the
            // Sleep all / Wake all menu rows (S16).
            let asleep_n = terms
                .iter()
                .filter(|t| t.asleep)
                .count();
            let any_running = terms
                .iter()
                .any(|t| presented_status(t.status, t.asleep) == PresentedStatus::Running);
            let any_asleep = terms
                .iter()
                .any(|t| presented_status(t.status, t.asleep) == PresentedStatus::Asleep);
            // Only a folded folder hides its members, so only then are their
            // signals gathered (an open folder's rows show their own).
            let signal = if folder.collapsed {
                folder_signal(
                    true,
                    terms.iter().any(|t| self.term_state(t) == TermState::NeedsYou),
                    terms.iter().any(|t| self.unread.contains(&t.id)),
                )
            } else {
                FolderSignal::None
            };
            let (resp, action) = self.folder_row(ui, folder, terms.len(), asleep_n, gi, signal);
            match action {
                FolderAction::Delete => {
                    self.modal = Some(Modal::ConfirmDeleteFolder(folder.id));
                }
                FolderAction::ToggleCollapse => {
                    self.send(C2D::SetFolderCollapsed {
                        id: folder.id,
                        collapsed: !folder.collapsed,
                    });
                }
                FolderAction::Dashboard => {
                    self.enter_dashboard(Some(folder.id));
                }
                FolderAction::Rename => {
                    self.start_rename(
                        RenameTarget::Folder(folder.id),
                        folder.name.clone(),
                        RenameHost::Row,
                    );
                }
                FolderAction::None => {}
            }
            let colors_ok = self.color_tags_supported();
            resp.context_menu(|ui| {
                menu_item_style(ui);
                if ui.button("New terminal here\u{2026}").clicked() {
                    // Launcher with the footer folder chip preset (§5.3/§4.2).
                    self.open_launcher(ui.ctx(), Some(folder.id));
                    ui.close();
                }
                if ui.button("Rename").clicked() {
                    self.start_rename(
                        RenameTarget::Folder(folder.id),
                        folder.name.clone(),
                        RenameHost::Row,
                    );
                    ui.close();
                }
                if colors_ok {
                    if let Some(pick) = color_tag_menu(ui, folder.color_tag) {
                        self.send(C2D::SetFolderColor { id: folder.id, tag: pick });
                        ui.close();
                    }
                }
                if ui.add_enabled(gi > 0, egui::Button::new("Move up")).clicked() {
                    self.send(C2D::MoveFolder { id: folder.id, delta: -1 });
                    ui.close();
                }
                if ui
                    .add_enabled(gi + 1 < folder_n, egui::Button::new("Move down"))
                    .clicked()
                {
                    self.send(C2D::MoveFolder { id: folder.id, delta: 1 });
                    ui.close();
                }
                // SLEEP §7.1/§8: folder sleep is ALWAYS a confirm modal (the
                // blind bulk act — it lists every target); folder wake is
                // additive (nothing can be lost) so it fires directly.
                if self.sleep_supported() && (any_running || any_asleep) {
                    ui.separator();
                    if any_running && ui.button("Sleep all").clicked() {
                        self.modal = Some(Modal::ConfirmSleepFolder(folder.id));
                        ui.close();
                    }
                    if any_asleep && ui.button("Wake all").clicked() {
                        self.send(C2D::WakeFolder { folder: folder.id });
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button(RichText::new("Delete folder").color(RED)).clicked() {
                    self.modal = Some(Modal::ConfirmDeleteFolder(folder.id));
                    ui.close();
                }
            });

            if !folder.collapsed {
                for (i, t) in terms.iter().enumerate() {
                    self.terminal_row(ui, t, Some(folder.id), i, terms.len());
                }
            }
            ui.add_space(6.0);
        }

        // Bug B: while a TERMINAL drag is armed the UNGROUPED section is
        // always revealed (TEXT_FAINT when it holds no rows — signal, not
        // decoration) and registers as a drop band, so a terminal can
        // always be dragged out of every folder.
        let term_drag = matches!(
            &self.drag,
            Some(d) if matches!(d.payload, DragPayload::Term { .. })
        );
        if !rows.loose.is_empty() || (term_drag && !rows.folders.is_empty()) {
            if !rows.folders.is_empty() {
                let hdr = ungrouped_header(ui, rows.loose.len());
                if term_drag {
                    self.drop_rows.push(DropRow::LooseZone { rect: hdr });
                }
            }
            for (i, t) in rows.loose.iter().enumerate() {
                self.terminal_row(ui, t, None, i, rows.loose.len());
            }
        }
        // Bug B: the empty tail below the last row is a "move out of
        // folders" band too — a release there used to cancel silently.
        if term_drag {
            let top = ui.cursor().top();
            let bottom = ui.clip_rect().bottom();
            if bottom - top > 6.0 {
                let x = ui.max_rect().x_range();
                self.drop_rows.push(DropRow::LooseZone {
                    rect: Rect::from_min_max(
                        Pos2::new(x.min, top),
                        Pos2::new(x.max, bottom),
                    ),
                });
            }
        }

        // Armed drag: hovered-slot marker + pointer ghost, over the rows.
        if self.drag.is_some() {
            self.paint_drag_feedback(ui);
        }

        // Only once the daemon has said so (its first snapshot applied —
        // the same latch as the central empty state): before that, "empty"
        // is just "not loaded yet", and the button flashed for a frame or
        // two on every cold launch.
        if self.first_snapshot_applied && self.state.terminals.is_empty() && self.state.folders.is_empty() {
            // §6.1: one clickable, zero prose — the button focuses the
            // embedded launcher's query in the central panel.
            ui.add_space(12.0);
            if ghost_button(ui, ui.available_width(), "New terminal", Some(Icon::Plus)).clicked()
            {
                // The embed lives in the CENTRAL panel: whether it even
                // exists yet, let alone has painted, depends on panel order
                // (`central::empty_state` creates it), and focusing an
                // unpainted id is the accesskit_consumer crash. Route through
                // the one entry point that both ensures the embed and ARMS
                // the focus intent for its query field to claim when it
                // paints.
                let ctx = ui.ctx().clone();
                self.open_launcher(&ctx, None);
            }
        }
    }

    /// Folder row (D21): painted rotating chevron, name, count. No status dot.
    /// Clicking the chevron zone collapses; clicking the name opens the folder
    /// dashboard (V-C); hover reveals ✕ (delete) and ✏ (inline rename, §5.4).
    /// A terminal drag hovering the row is a move-into target (§5.5); the row
    /// itself arms a folder-reorder drag (Bug B). `gi` is the painted folder
    /// ordinal (order-sorted).
    pub(super) fn folder_row(
        &mut self,
        ui: &mut egui::Ui,
        folder: &crate::state::Folder,
        count: usize,
        asleep_n: usize,
        gi: usize,
        signal: FolderSignal,
    ) -> (egui::Response, FolderAction) {
        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), 30.0),
            Sense::click_and_drag(),
        );
        // Every part of the row is a click target (chevron, name, ✏, ✕):
        // the same hand the terminal rows show.
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        // Drag arming (Bug B, §5.5 grammar): egui's decided-drag threshold
        // (~6px of travel) keeps clicks, the chevron/✕/✏ zones, and context
        // menus unaffected. Ghost = dot-less "name · count".
        if resp.drag_started() && self.drag.is_none() && self.renaming.is_none() {
            let grab = resp
                .interact_pointer_pos()
                .map(|p| p - rect.min)
                .unwrap_or(Vec2::new(20.0, 15.0));
            self.drag = Some(DragState {
                payload: DragPayload::Folder { id: folder.id },
                name: format!("{} \u{b7} {}", folder.name, count),
                dot: TEXT_MUTED,
                grab,
            });
        }
        let dragging = self.drag.is_some();
        let drag_source = matches!(
            &self.drag,
            Some(DragState { payload: DragPayload::Folder { id }, .. }) if *id == folder.id
        );
        let t = ui.ctx().animate_bool_with_time(
            resp.id,
            resp.hovered() && !dragging,
            HOVER_T,
        );
        let close_rect =
            Rect::from_center_size(Pos2::new(rect.max.x - 13.0, rect.center().y), Vec2::splat(22.0));
        let pencil_rect = close_rect.translate(Vec2::new(-22.0, 0.0));
        let pointer = ui.ctx().pointer_latest_pos();
        let over_close = resp.hovered() && pointer.is_some_and(|p| close_rect.contains(p));
        let over_pencil = resp.hovered() && pointer.is_some_and(|p| pencil_rect.contains(p));
        let renaming_here = matches!(
            &self.renaming,
            Some(rn) if rn.target == RenameTarget::Folder(folder.id) && rn.host == RenameHost::Row
        );
        // The folder whose dashboard fills the centre wears the selection
        // fill, as the shown terminal's row does in terminal view.
        let active = matches!(self.central_view, CentralView::Dashboard(Some(id)) if id == folder.id);
        let sel_t = ui.ctx().animate_bool_with_time(resp.id.with("sel"), active, HOVER_T);
        // Owned painter: the rename editor below needs `&mut ui`.
        let painter = ui.painter().clone();
        let hover_fill = OV_HOVER.gamma_multiply(t.min(1.0));
        let sel_fill = ACCENT_SUBTLE.gamma_multiply(sel_t);
        if t > 0.0 {
            painter.rect_filled(rect, CornerRadius::same(6), hover_fill);
        }
        if sel_t > 0.0 {
            painter.rect_filled(rect, CornerRadius::same(6), sel_fill);
        }
        if signal == FolderSignal::NeedsYou {
            // A folded member waits on the user: the terminal row's faint
            // amber edge bar, on the folder that hides it (the signal wins
            // the edge over a color tag, exactly as on terminal rows).
            let bar = Rect::from_min_max(
                Pos2::new(rect.min.x, rect.min.y + 4.0),
                Pos2::new(rect.min.x + 2.0, rect.max.y - 4.0),
            );
            painter.rect_filled(bar, CornerRadius::same(1), ATTENTION.gamma_multiply(0.55));
        } else if let Some(col) = tag_color(folder.color_tag) {
            // Color tag (task #22): a 3px bar hugging the left edge — the
            // selection-bar grammar. Untagged rows are pixel-identical.
            let bar = Rect::from_min_max(
                Pos2::new(rect.min.x, rect.min.y + 4.0),
                Pos2::new(rect.min.x + 3.0, rect.max.y - 4.0),
            );
            painter.rect_filled(bar, CornerRadius::same(1), col);
        }
        // Chevron: ONE polyline (a clean joint, not two butt-capped
        // segments) that turns a quarter as the folder opens/folds, and
        // brightens while the pointer is over its click zone (the left
        // 24px toggles; the rest of the row opens the dashboard).
        let over_chevron =
            resp.hovered() && !dragging && pointer.is_some_and(|p| p.x < rect.min.x + 24.0);
        let open_t = ui.ctx().animate_bool_with_time(
            resp.id.with("chevron"),
            !folder.collapsed,
            CHEVRON_T,
        );
        let chev_hot =
            ui.ctx().animate_bool_with_time(resp.id.with("chevron-hot"), over_chevron, HOVER_T);
        let cc = Pos2::new(rect.min.x + 12.0, rect.center().y);
        painter.add(egui::Shape::line(
            chevron_points(cc, open_t).to_vec(),
            Stroke::new(1.5, lerp_col(TEXT_MUTED, TEXT, chev_hot)),
        ));
        // Rest-state right cluster, measured up front so the name knows
        // where to stop: [unread dot] [☾ asleep] [total]. The total is
        // always the right-most figure, so every folder's count means the
        // same thing in the same place.
        let count_col = if signal == FolderSignal::NeedsYou { ATTENTION } else { TEXT_MUTED };
        let (total, moon_n) = folder_badge(count, asleep_n);
        let ng = painter.layout_no_wrap(total, FontId::proportional(11.0), count_col);
        let num_left = rect.max.x - 8.0 - ng.size().x;
        let mg = moon_n.map(|n| painter.layout_no_wrap(n, FontId::proportional(11.0), TEXT_MUTED));
        // The asleep figure 8px left of the total; its moon 7px left of
        // that (the bite, r·0.55 right and r·0.85 wide, then clears the
        // digits by a pixel instead of shaving their edge).
        let moon_num_left = mg.as_ref().map_or(num_left, |g| num_left - 8.0 - g.size().x);
        let moon_c = Pos2::new(moon_num_left - 7.0, rect.center().y);
        let mut rest_left = if asleep_n > 0 { moon_c.x - 4.0 } else { num_left };
        let unread_c = Pos2::new(rest_left - 8.0, rect.center().y);
        if signal == FolderSignal::Unread {
            rest_left = unread_c.x - 3.0;
        }
        // The right side yields entirely to an inline rename (the editor
        // takes the row's width); otherwise ✏/✕ ride the hover.
        let cluster_up = t > 0.02 && !dragging && !renaming_here;
        let mut name_cut = false;
        if renaming_here {
            // Editor text margin is 4: starting 4 left of the name keeps
            // the first glyph on the exact pixel the name was painted at.
            let er = Rect::from_min_max(
                Pos2::new(rect.min.x + 20.0, rect.center().y - 11.0),
                Pos2::new(rect.max.x - 8.0, rect.center().y + 11.0),
            );
            self.rename_editor(ui, er, semibold(13.0));
        } else {
            // +24: the same x as an ungrouped terminal's name (row x0 8 +
            // dot lane 16) — top-level names share one left edge. A long
            // name is END-ellipsized (folder names are prose: "Production
            // servers and…", not "Production ser…e staging fleet") short of
            // whatever sits on its right (the count at rest, the ✏/✕ cluster
            // on hover) instead of running under it and off the edge.
            let font = semibold(13.0);
            let x = rect.min.x + 24.0;
            let right = if cluster_up { pencil_rect.min.x } else { rest_left } - NAME_GAP;
            let name = fit_px(&painter, &folder.name, &font, right - x, end_cut);
            name_cut = name != folder.name;
            painter.text(Pos2::new(x, rect.center().y), Align2::LEFT_CENTER, name, font, TEXT);
        }
        // Right side: ✕ (delete) and ✏ (rename) fade in on hover as the
        // count fades out (a cross-fade on the one hover timeline, not a
        // swap). Neither shows while a drag is armed (the row is a target).
        // Each glyph cell's wash fades on its own timeline, so sliding
        // between ✏ and ✕ glides instead of blinking.
        let close_t =
            ui.ctx().animate_bool_with_time(resp.id.with("x-hot"), cluster_up && over_close, HOVER_T);
        let pencil_t =
            ui.ctx().animate_bool_with_time(resp.id.with("pen-hot"), cluster_up && over_pencil, HOVER_T);
        if cluster_up {
            if close_t > 0.0 {
                painter.rect_filled(close_rect, CornerRadius::same(6), danger_wash(close_t.min(t)));
            }
            let col = if over_close { DANGER_HOVER } else { TEXT_MUTED };
            draw_icon(
                &painter,
                close_rect.shrink(7.0),
                Icon::Close,
                col.gamma_multiply(t.min(1.0)),
            );
            if pencil_t > 0.0 {
                painter.rect_filled(
                    pencil_rect,
                    CornerRadius::same(6),
                    OV_PRESSED.gamma_multiply(pencil_t.min(t)),
                );
            }
            let pcol = if over_pencil { TEXT } else { TEXT_MUTED };
            draw_icon(
                &painter,
                pencil_rect.shrink(7.0),
                Icon::Pencil,
                pcol.gamma_multiply(t.min(1.0)),
            );
        }
        if !dragging && !renaming_here && t < 1.0 {
            let mut rest = painter.clone();
            rest.multiply_opacity(1.0 - t);
            if signal == FolderSignal::Unread {
                rest.circle_filled(unread_c, 3.0, ACCENT);
            }
            if asleep_n > 0 {
                // SLEEP §7.1: a `☾ n` badge (n = asleep members) beside the
                // total while any member sleeps. Painter moon — never a font
                // glyph (S14).
                // Painted before the digits so its bite can never cover them.
                let row_bg = composite_over(composite_over(BG_SIDEBAR_LIFT, hover_fill), sel_fill);
                draw_moon(&rest, moon_c, 4.0, TEXT_MUTED, row_bg);
            }
            let ny = rect.center().y - ng.size().y / 2.0;
            if let Some(g) = mg {
                rest.galley(Pos2::new(moon_num_left, ny), g, TEXT_MUTED);
            }
            rest.galley(Pos2::new(num_left, ny), ng, count_col);
        }
        // Mouse-first: the glyphs say what they do, the chevron which way
        // it turns, and a shortened name gives its full text.
        let tip = if dragging || renaming_here {
            None
        } else if over_close {
            Some("Delete folder".to_string())
        } else if over_pencil {
            Some("Rename".to_string())
        } else if over_chevron {
            Some(if folder.collapsed { "Expand" } else { "Collapse" }.to_string())
        } else if name_cut {
            Some(folder.name.clone())
        } else {
            None
        };
        let resp = match tip {
            Some(s) => resp.on_hover_text(s),
            None => resp,
        };
        // Drop-slot map (§5.5): for terminal drags the whole folder row is a
        // move-into target (collapsed or not); for folder drags it splits at
        // the midline into reorder slots (Bug B) — `slot_hit` picks per
        // payload.
        if dragging {
            self.drop_rows.push(DropRow::Folder { rect, id: folder.id, idx: gi });
        }
        // Source folder dims like source terminal rows while its ghost
        // rides the pointer (Bug B).
        if drag_source {
            painter.rect_filled(rect, CornerRadius::same(6), BG_SIDEBAR_LIFT.gamma_multiply(0.6));
        }
        let action = if resp.clicked() {
            match resp.interact_pointer_pos() {
                Some(p) if close_rect.contains(p) => FolderAction::Delete,
                Some(p) if pencil_rect.contains(p) => FolderAction::Rename,
                // Left ~24px is the chevron affordance; the rest is the name.
                Some(p) if p.x < rect.min.x + 24.0 => FolderAction::ToggleCollapse,
                Some(_) => FolderAction::Dashboard,
                None => FolderAction::None,
            }
        } else {
            FolderAction::None
        };
        (resp, action)
    }

    pub(super) fn terminal_row(
        &mut self,
        ui: &mut egui::Ui,
        t: &crate::state::TerminalMeta,
        group: Option<Uuid>,
        idx: usize,
        group_len: usize,
    ) {
        let indent = group.is_some();
        // Selected = what the centre shows: a dashboard leaves no terminal
        // row lit (the folder row it belongs to is, for a folder's own).
        let selected = self.shows_terminal(t.id);
        let unread = self.unread.contains(&t.id);

        let state = self.term_state(t);
        let bursts = self.activity.get(&t.id).map(|s| s.bursts).unwrap_or(0);
        // LOW-7: one clone of the OSC title (it was cloned here and cloned
        // AGAIN at the sub-line below). An uninformative title (empty, or the
        // default program path conhost sets: `C:\WINDOWS\…\powershell.exe`)
        // is normalized to None up front so the second line never shows it.
        let title: Option<String> = self
            .terms
            .get(&t.id)
            .and_then(|b| b.title.clone())
            .filter(|s| central::informative_title(s));
        let compact = self.prefs.compact;
        let row_h = if compact { 30.0 } else { 46.0 };
        let time = ui.input(|i| i.time);

        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), row_h),
            Sense::click_and_drag(),
        );
        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);

        // Drag arming (§5.5): egui's decided-drag threshold (~6px of travel)
        // keeps plain clicks and context menus unaffected.
        if resp.drag_started() && self.drag.is_none() && self.renaming.is_none() {
            let grab = resp
                .interact_pointer_pos()
                .map(|p| p - rect.min)
                .unwrap_or(Vec2::new(20.0, 14.0));
            let dot = state.colour();
            self.drag = Some(DragState {
                payload: DragPayload::Term { id: t.id, from: t.folder },
                name: t.name.clone(),
                dot,
                grab,
            });
        }
        let dragging = self.drag.is_some();
        let drag_source = matches!(
            &self.drag,
            Some(DragState { payload: DragPayload::Term { id, .. }, .. }) if *id == t.id
        );
        let renaming_here = matches!(
            &self.renaming,
            Some(rn) if rn.target == RenameTarget::Term(t.id) && rn.host == RenameHost::Row
        );

        let hover_t = ui.ctx().animate_bool_with_time(
            resp.id,
            resp.hovered() && !dragging,
            HOVER_T,
        );
        let sel_t = ui.ctx().animate_bool_with_time(
            resp.id.with("sel"),
            selected,
            HOVER_T,
        );
        // Owned painter: the rename editor below needs `&mut ui`.
        let painter = ui.painter().clone();

        // Hover UNDER selection (both overlays are translucent). The hover
        // fill used to be skipped as soon as the row was selected, so a
        // click dropped the hovered fill to nothing for a frame before the
        // selection faded in (a dip on every click), and a selected row
        // never answered the pointer. Layered, the click is one smooth
        // ramp and the selected row lifts a step under the pointer.
        let hover_fill = OV_HOVER.gamma_multiply(hover_t.min(1.0));
        let sel_fill = ACCENT_SUBTLE.gamma_multiply(sel_t);
        if hover_t > 0.0 {
            painter.rect_filled(rect, CornerRadius::same(6), hover_fill);
        }
        let needs_you = state == TermState::NeedsYou;
        let tag = if needs_you { None } else { tag_color(t.color_tag) };
        if sel_t > 0.0 {
            painter.rect_filled(rect, CornerRadius::same(6), sel_fill);
        }
        // Final-B: ONE signal bar slot (2px, inset 3px; one more beside a
        // 3px color tag; 6px clear of the fill's corners). Waiting paints it
        // amber, replacing the selection's indigo (the selected fill still
        // says "selected"): the two used to sit side by side as a `||`.
        if let Some((col, bx)) = signal_bar(needs_you, sel_t, tag.is_some()) {
            let bx = rect.min.x + bx;
            let bar = Rect::from_min_max(
                Pos2::new(bx, rect.min.y + SEL_BAR_INSET),
                Pos2::new(bx + 2.0, rect.max.y - SEL_BAR_INSET),
            );
            painter.rect_filled(bar, CornerRadius::same(1), col);
        }
        // The color tag (task #22) keeps the very edge; waiting hides it
        // while latched (the signal wins the row's edge).
        if let Some(col) = tag {
            // Color tag (task #22): 3px identity bar, selection-bar grammar.
            // Untagged rows are pixel-identical to before the feature.
            let bar = Rect::from_min_max(
                Pos2::new(rect.min.x, rect.min.y + SEL_BAR_INSET),
                Pos2::new(rect.min.x + 3.0, rect.max.y - SEL_BAR_INSET),
            );
            painter.rect_filled(bar, CornerRadius::same(1), col);
        }

        let x0 = rect.min.x + 8.0 + if indent { 12.0 } else { 0.0 };
        // Vertical anchors: single centred line when compact, else two lines.
        let (line1_y, line2_y) = if compact {
            (rect.center().y, rect.center().y)
        } else {
            (rect.min.y + 16.0, rect.min.y + 33.0)
        };

        // State dot (V-A): Working pulses, Idle is steady muted, NeedsYou is
        // amber, Asleep is the crescent moon (SLEEP S14 — painter-drawn, its
        // bite filled with THIS row's current computed fill so it stays a
        // crescent under hover/selection), Dead is a hollow ring.
        // r3-04 (S1): the one state and the one dot painter. The moon's
        // bite takes the same two layers the row painted, in the same order.
        let dot_c = Pos2::new(x0 + 4.0, line1_y);
        let row_bg = composite_over(composite_over(BG_SIDEBAR_LIFT, hover_fill), sel_fill);
        paint_state_dot(&painter, dot_c, 4.0, state, row_bg, time);

        let presented = presented_status(t.status, t.asleep);
        let asleep_row = matches!(
            presented,
            PresentedStatus::Asleep | PresentedStatus::Sleeping
        );
        let dead = t.status == TermStatus::Dead;

        // Hover action cluster geometry (§5.2), right-to-left: ✕ (delete,
        // confirm), ✏ (inline rename), and for dead rows ↻ (Restore) in the
        // slot nearest the text — revival is the easy target. 22px hit
        // rects, adjacent cells.
        let close_rect =
            Rect::from_center_size(Pos2::new(rect.max.x - 13.0, line1_y), Vec2::splat(22.0));
        let pencil_rect = close_rect.translate(Vec2::new(-22.0, 0.0));
        let restore_rect = pencil_rect.translate(Vec2::new(-22.0, 0.0));
        let cluster_left = if dead { restore_rect.min.x } else { pencil_rect.min.x };
        // The right side yields entirely to an inline rename (the editor
        // spans to the row's right edge).
        let cluster_up = hover_t > 0.02 && !dragging && !renaming_here;
        // Line 1's rest-state right edge (burst pill / unread dot), so the
        // name is ellipsized short of it rather than running under it. The
        // pill geometry mirrors icons::burst_badge (10px label + 10, min 16).
        let badge_label = (!compact && bursts > 0)
            .then(|| if bursts > 9 { "9+".to_string() } else { bursts.to_string() });
        let rest_right = if let Some(l) = &badge_label {
            let lw = painter
                .layout_no_wrap(l.clone(), FontId::proportional(10.0), TEXT_SECONDARY)
                .size()
                .x;
            rect.max.x - 10.0 - (lw + 10.0).max(16.0) - NAME_GAP
        } else if compact && unread {
            rect.max.x - 13.0 - NAME_GAP
        } else {
            rect.max.x - 8.0
        };
        let name_right = if cluster_up { cluster_left - NAME_GAP } else { rest_right };

        let mut name_cut = false;
        if renaming_here {
            // Editor text margin is 4: starting 4 left of the name keeps
            // the first glyph on the exact pixel the name was painted at.
            let er = Rect::from_min_max(
                Pos2::new(x0 + 12.0, line1_y - 11.0),
                Pos2::new(rect.max.x - 8.0, line1_y + 11.0),
            );
            self.rename_editor(ui, er, FontId::proportional(13.0));
        } else {
            // SLEEP §7.1: asleep rows read dormant — name drops to muted
            // (hover lifts it only to secondary, never full brightness).
            let (name_col, hover_col) = if asleep_row {
                (TEXT_MUTED, TEXT_SECONDARY)
            } else if selected {
                (TEXT, TEXT)
            } else {
                (TEXT_SECONDARY, TEXT)
            };
            let font = FontId::proportional(13.0);
            let col = lerp_col(name_col, hover_col, hover_t);
            let name = fit_px(&painter, &t.name, &font, name_right - (x0 + 16.0), middle_cut);
            name_cut = name != t.name;
            painter.text(Pos2::new(x0 + 16.0, line1_y), Align2::LEFT_CENTER, name, font, col);
        }

        let pointer = ui.ctx().pointer_latest_pos();
        // Second line (comfortable only): what the terminal says it's doing
        // (OSC title), else how long it's been quiet (V-B). Dead rows say a
        // static, honest "exited" — no persisted death-time exists and the
        // idle timer was lying (F13). Asleep rows say so (S14 — dormant, not
        // died; the Sleeping transient names the drain).
        // remote-persistence: a held ssh terminal says so — quietly, on
        // hover only (hover-only chrome); "attached elsewhere" is the one
        // state shown at rest, because it changes what Retry means.
        let persist = t.persist.as_ref();
        let held = persist.is_some_and(|p| p.held);
        let elsewhere = persist.is_some_and(|p| p.elsewhere);
        // E1: Retry here (another device holds the session, or its end
        // could not be confirmed) — a hover-revealed word on the second
        // line, right after the state it answers.
        let retry_here = presented == PresentedStatus::Dead && !t.reconnecting && persist.is_some_and(|p| p.retry) && self.persist_supported();
        let orphans = persist.map_or(0, |p| p.orphans);
        let mut retry_rect: Option<Rect> = None;
        if !compact {
            let fixed = |w: String| SubLine { lead: None, body: w, tail: None };
            let line = match presented {
                PresentedStatus::Asleep => fixed("asleep".into()),
                PresentedStatus::Sleeping => fixed("sleeping\u{2026}".into()),
                PresentedStatus::Dead if retry_here && !elsewhere => fixed("end not confirmed".into()),
                PresentedStatus::Dead if elsewhere && !t.reconnecting => fixed("attached elsewhere".into()),
                // SSH auto-reconnect supervision in progress: the row says
                // so through the between-attempt Dead transients AND the
                // in-flight attempt (status flaps; the flag doesn't).
                PresentedStatus::Dead if t.reconnecting => fixed("reconnecting\u{2026}".into()),
                PresentedStatus::Dead => fixed("exited".into()),
                PresentedStatus::Running if t.reconnecting => fixed("reconnecting\u{2026}".into()),
                // E3: the one-time surface of an orphan this PC left on
                // the host (until the user opens the session list).
                PresentedStatus::Running if orphans > 0 => fixed(format!(
                    "{orphans} earlier session{} still running",
                    if orphans == 1 { "" } else { "s" }
                )),
                // A live terminal: ONE vocabulary (`sub_line`) - waiting,
                // exit N, the running command and how long, idle and for
                // how long. Never a bare "11s".
                PresentedStatus::Running => {
                    let blocks = self.row_blocks(t.id);
                    let quiet_secs = self
                        .activity
                        .get(&t.id)
                        .map_or(0, |s| s.last_output.elapsed().as_secs());
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    // The line ticks on its own clock (a quiet row gets no
                    // other frames): repaint when its words next change.
                    let tick = match &blocks.open {
                        Some((_, started)) => span_next_tick(now_ms.saturating_sub(*started) / 1000),
                        None if quiet_secs < 60 => 60 - quiet_secs,
                        None => span_next_tick(quiet_secs),
                    };
                    ui.ctx().request_repaint_after(Duration::from_secs(tick.max(1)));
                    sub_line(&SubFacts {
                        state,
                        blocks: &blocks,
                        now_ms,
                        quiet_secs,
                        title: title.as_deref(),
                        // final-c's restart casualty flag: the row names
                        // the program the restart stopped while idle.
                        stopped: self.stopped_by_restart(t.id),
                    })
                }
            };
            // Hover-revealed words that follow the state on this line:
            // "Retry here" (an action) or "\u{b7} persistent" (a held session).
            // They used to be spliced INTO the text (re-eliding it mid-
            // hover) or gated on line 1's cluster edge, which no real row
            // ever cleared - so Retry here never showed. Now they get their
            // own reserved room on hover and fade in with it.
            let sub_font = FontId::proportional(11.0);
            let persist_word = matches!(presented, PresentedStatus::Running)
                && held
                && !t.reconnecting
                && orphans == 0;
            let extra = if cluster_up && retry_here {
                Some(("Retry here", true))
            } else if cluster_up && persist_word {
                Some(("\u{b7} persistent", false))
            } else {
                None
            };
            let measure = |w: &str| painter.layout_no_wrap(w.to_string(), sub_font.clone(), TEXT).size().x;
            let extra_w = extra.map_or(0.0, |(w, _)| measure(w) + 8.0);
            // Lead (the state word, in its S1 colour) and tail (how long)
            // are never elided; the body (a command, a title) is END-elided
            // into what is left - a command's start says what it is.
            let sep = " \u{b7} ";
            let x = x0 + 16.0;
            let right = rect.max.x - 8.0 - extra_w;
            let tail = line.tail.as_ref().map(|t| format!("{sep}{t}"));
            let tail_w = tail.as_deref().map_or(0.0, measure);
            let mut sub_rect = Rect::from_min_size(Pos2::new(x, line2_y), Vec2::ZERO);
            let mut at = x;
            if let Some((word, st)) = &line.lead {
                let lead = if line.body.is_empty() { word.clone() } else { format!("{word}{sep}") };
                sub_rect = painter.text(Pos2::new(at, line2_y), Align2::LEFT_CENTER, lead, sub_font.clone(), st.colour());
                at = sub_rect.max.x;
            }
            if !line.body.is_empty() {
                let body = fit_px(&painter, &line.body, &sub_font, (right - at - tail_w).max(0.0), end_cut);
                sub_rect = painter.text(Pos2::new(at, line2_y), Align2::LEFT_CENTER, body, sub_font.clone(), TEXT_MUTED);
                at = sub_rect.max.x;
            }
            if let Some(tail) = tail {
                sub_rect = painter.text(Pos2::new(at, line2_y), Align2::LEFT_CENTER, tail, sub_font.clone(), TEXT_MUTED);
            }
            if let Some((word, is_action)) = extra {
                let at = Pos2::new(sub_rect.max.x + if is_action { 8.0 } else { 4.0 }, line2_y);
                let a = hover_t.min(1.0);
                if is_action {
                    let g = painter.layout_no_wrap(word.to_string(), sub_font.clone(), ACCENT);
                    let r = Rect::from_min_size(
                        Pos2::new(at.x, at.y - g.size().y / 2.0),
                        g.size(),
                    )
                    .expand(3.0);
                    let hot = resp.hovered() && pointer.is_some_and(|p| r.contains(p));
                    let col = if hot { ACCENT_HOVER } else { ACCENT };
                    painter.text(at, Align2::LEFT_CENTER, word, sub_font, col.gamma_multiply(a));
                    retry_rect = Some(r);
                } else {
                    painter.text(at, Align2::LEFT_CENTER, word, sub_font, TEXT_MUTED.gamma_multiply(a));
                }
            }
        }

        // Right side: hover action cluster, else the burst badge / unread
        // dot.
        let over_close = resp.hovered() && pointer.is_some_and(|p| close_rect.contains(p));
        let over_pencil = resp.hovered() && pointer.is_some_and(|p| pencil_rect.contains(p));
        let over_restore =
            dead && resp.hovered() && pointer.is_some_and(|p| restore_rect.contains(p));
        // Each glyph cell's wash fades on its own timeline, so sliding
        // along the cluster glides instead of blinking cell to cell.
        let close_t =
            ui.ctx().animate_bool_with_time(resp.id.with("x-hot"), cluster_up && over_close, HOVER_T);
        let pencil_t =
            ui.ctx().animate_bool_with_time(resp.id.with("pen-hot"), cluster_up && over_pencil, HOVER_T);
        let restore_t =
            ui.ctx().animate_bool_with_time(resp.id.with("re-hot"), cluster_up && over_restore, HOVER_T);
        // The pill/dot fades out as the cluster fades in, on the one hover
        // timeline (it used to vanish on the first hovered frame and pop
        // back after the cluster had faded out).
        if cluster_up {
            // Every glyph cell answers the pointer with a fill, not only ✕:
            // ✏ and ↻ get the neutral pressed-step wash, ✕ its red one.
            if close_t > 0.0 {
                painter.rect_filled(close_rect, CornerRadius::same(6), danger_wash(close_t.min(hover_t)));
            }
            let col = if over_close { DANGER_HOVER } else { TEXT_MUTED };
            draw_icon(
                &painter,
                close_rect.shrink(7.0),
                Icon::Close,
                col.gamma_multiply(hover_t.min(1.0)),
            );
            if pencil_t > 0.0 {
                painter.rect_filled(
                    pencil_rect,
                    CornerRadius::same(6),
                    OV_PRESSED.gamma_multiply(pencil_t.min(hover_t)),
                );
            }
            let pcol = if over_pencil { TEXT } else { TEXT_MUTED };
            draw_icon(
                &painter,
                pencil_rect.shrink(7.0),
                Icon::Pencil,
                pcol.gamma_multiply(hover_t.min(1.0)),
            );
            if dead {
                if restore_t > 0.0 {
                    painter.rect_filled(
                        restore_rect,
                        CornerRadius::same(6),
                        OV_PRESSED.gamma_multiply(restore_t.min(hover_t)),
                    );
                }
                let rcol = if over_restore { TEXT } else { TEXT_MUTED };
                draw_icon(
                    &painter,
                    restore_rect.shrink(7.0),
                    Icon::Rerun,
                    rcol.gamma_multiply(hover_t.min(1.0)),
                );
            }
        }
        if !renaming_here && (hover_t < 1.0 || dragging) {
            let mut rest = painter.clone();
            if !dragging {
                rest.multiply_opacity(1.0 - hover_t);
            }
            if let Some(label) = &badge_label {
                // Burst-count pill (V-B): count of unread output bursts, capped 9+.
                let is_amber = needs_you;
                burst_badge(&rest, Pos2::new(rect.max.x - 10.0, line1_y), label, is_amber);
            } else if compact && unread {
                // Amber beside an amber NeedsYou dot (the pill's rule).
                let c = if needs_you { ATTENTION } else { ACCENT };
                rest.circle_filled(Pos2::new(rect.max.x - 10.0, line1_y), 3.0, c);
            }
        }

        // Hover text, built only while hovered (no per-frame format!):
        // the glyph under the pointer says what it does; otherwise the
        // honest remote-persistence one-liner (not persistent and why,
        // attached elsewhere, the logind/linger explanation); otherwise a
        // shortened name gives its full text. Nothing mid-drag or rename.
        let over_retry = retry_rect.is_some_and(|r| pointer.is_some_and(|p| r.contains(p)));
        let tip: Option<String> = if !resp.hovered() || dragging || renaming_here || over_retry {
            None
        } else if over_close {
            Some("Delete".into())
        } else if over_pencil {
            Some("Rename".into())
        } else if over_restore {
            let retry = persist.is_some_and(|p| p.retry);
            Some(row_revive_label(presented, retry, self.persist_supported()).into())
        } else {
            match persist {
                Some(p) if !p.ask_host.is_empty() => Some(format!(
                    "Pulse can keep your ssh session on {} running while this PC is off \u{2014} right-click to choose",
                    p.ask_host
                )),
                Some(p) if !p.note.is_empty() => Some(p.note.clone()),
                Some(p) if p.orphans > 0 => Some(format!(
                    "{} earlier session{} of this PC still running on this host with no terminal \u{2014} right-click \u{2192} Sessions on this host to attach or end {}",
                    p.orphans,
                    if p.orphans == 1 { "" } else { "s" },
                    if p.orphans == 1 { "it" } else { "them" }
                )),
                _ => name_cut.then(|| t.name.clone()),
            }
        };
        let resp = match tip {
            Some(s) => resp.on_hover_text(s),
            None => resp,
        };

        if resp.clicked() {
            let pos = resp.interact_pointer_pos();
            if pos.is_some_and(|p| close_rect.contains(p)) {
                self.modal = Some(Modal::ConfirmDeleteTerminal(t.id));
            } else if pos.is_some_and(|p| pencil_rect.contains(p)) {
                self.start_rename(RenameTarget::Term(t.id), t.name.clone(), RenameHost::Row);
            } else if dead && pos.is_some_and(|p| restore_rect.contains(p)) {
                self.send(C2D::RestartTerminal { id: t.id });
            } else if retry_rect.is_some_and(|r| pos.is_some_and(|p| r.contains(p))) {
                // Reattach HERE: the launch takes the session back.
                self.send(C2D::RestartTerminal { id: t.id });
            } else {
                self.select_terminal(t.id);
            }
        }
        // Double-click the name = inline rename (§5.4); the pair's first
        // click already selected the row.
        if !renaming_here
            && resp.double_clicked()
            && resp
                .interact_pointer_pos()
                .is_some_and(|p| p.x >= x0 && p.x < cluster_left && !retry_rect.is_some_and(|r| r.contains(p)))
        {
            self.start_rename(RenameTarget::Term(t.id), t.name.clone(), RenameHost::Row);
        }

        // Drop-slot map (§5.5): this row's painted position in its group.
        if dragging {
            self.drop_rows.push(DropRow::Term { rect, folder: group, idx });
        }
        // Source row dims to ~40% while its ghost rides the pointer: the
        // sidebar surface composited over it at 60% (fill shift, no stroke).
        if drag_source {
            painter.rect_filled(rect, CornerRadius::same(6), BG_SIDEBAR_LIFT.gamma_multiply(0.6));
        }

        resp.context_menu(|ui| self.terminal_context_menu(ui, t, Some((idx, group_len))));
    }

    /// A terminal's right-click menu: rename, duplicate, colour, move,
    /// lifecycle (sleep / wake / restore / kill), restore-after-reboot, the
    /// ssh options and delete. One function so every surface that shows a
    /// terminal (sidebar rows today; dashboard cards can call it too) offers
    /// the same menu. `reorder`: the terminal's (index, length) in its
    /// group, which disables the no-op Move up / Move down at the ends;
    /// `None` (a surface that does not know the order) leaves both on.
    pub(super) fn terminal_context_menu(
        &mut self,
        ui: &mut egui::Ui,
        t: &crate::state::TerminalMeta,
        reorder: Option<(usize, usize)>,
    ) {
        let colors_ok = self.color_tags_supported();
        let presented = presented_status(t.status, t.asleep);
        menu_item_style(ui);
            if ui.button("Rename").clicked() {
                self.start_rename(
                    RenameTarget::Term(t.id),
                    t.name.clone(),
                    RenameHost::Row,
                );
                ui.close();
            }
            // QOL §7.1: same program in the terminal's CURRENT cwd —
            // covers "new terminal in same directory" with one obvious
            // gesture. Claude duplicates mint a FRESH session id.
            if ui.button("Duplicate").clicked() {
                self.duplicate_terminal(t);
                ui.close();
            }
            if colors_ok {
                if let Some(pick) = color_tag_menu(ui, t.color_tag) {
                    self.send(C2D::SetColorTag { id: t.id, tag: pick });
                    ui.close();
                }
            }
            ui.menu_button("Move to", |ui| {
                menu_item_style(ui);
                // Where the terminal already lives is shown, disabled:
                // the list reads as "here, or one of these", and the
                // no-op destination can't be picked.
                if ui
                    .add_enabled(t.folder.is_some(), egui::Button::new("Ungrouped"))
                    .clicked()
                {
                    self.send(C2D::MoveTerminal { id: t.id, folder: None });
                    ui.close();
                }
                let mut folders = self.state.folders.clone();
                folders.sort_by_key(|f| f.order);
                for f in folders {
                    if ui
                        .add_enabled(
                            t.folder != Some(f.id),
                            egui::Button::new(&f.name).wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        self.send(C2D::MoveTerminal {
                            id: t.id,
                            folder: Some(f.id),
                        });
                        ui.close();
                    }
                }
            });
            // No-op moves at the ends of the group are shown disabled
            // rather than closing the menu having done nothing.
            if ui.add_enabled(reorder.is_none_or(|(i, _)| i > 0), egui::Button::new("Move up")).clicked() {
                self.send(C2D::ReorderTerminal { id: t.id, delta: -1 });
                ui.close();
            }
            if ui
                .add_enabled(reorder.is_none_or(|(i, n)| i + 1 < n), egui::Button::new("Move down"))
                .clicked()
            {
                self.send(C2D::ReorderTerminal { id: t.id, delta: 1 });
                ui.close();
            }
            ui.separator();
            // SLEEP §7.1: the lifecycle rows follow the PRESENTED status
            // (lifecycle_menu_label, unit-pinned): Running → Sleep (+ the
            // existing Kill), Asleep → Wake, Dead → Restore, Sleeping →
            // nothing (the drain resolves in under a second). Sleep entry
            // points hide against a pre-proto-9 daemon (skew window).
            match lifecycle_menu_label(presented) {
                Some("Sleep") => {
                    if self.sleep_supported() && ui.button("Sleep").clicked() {
                        // Gate GUI-side (S8): idle sleeps are instant;
                        // busy evidence gets the confirm modal naming it.
                        match self.sleep_gate_evidence(t.id) {
                            None => {
                                // C2: un-collapse + resize back BEFORE
                                // the sleep so the freeze-frame captures
                                // the reserved-size grid (wake geometry
                                // consistency).
                                self.prepare_sleep_geometry(t.id);
                                self.send(C2D::SleepTerminal { id: t.id });
                            }
                            Some(_) => self.modal = Some(Modal::ConfirmSleep(t.id)),
                        }
                        ui.close();
                    }
                    if ui.button("Kill process").clicked() {
                        self.send(C2D::KillTerminal { id: t.id });
                        ui.close();
                    }
                }
                Some("Wake") => {
                    if ui.button("Wake").clicked() {
                        // RestartTerminal IS wake: launch() clears the
                        // asleep flag in its success mutate (S3/S5).
                        self.send(C2D::RestartTerminal { id: t.id });
                        ui.close();
                    }
                }
                Some(_) => {
                    // L: ONE entry for the one action (RestartTerminal) —
                    // named "Retry here" where a held session offers a
                    // retry, "Restore" otherwise.
                    let retry = t.persist.as_ref().is_some_and(|p| p.retry);
                    if ui.button(dead_restart_label(t.status, retry, self.persist_supported())).clicked() {
                        self.send(C2D::RestartTerminal { id: t.id });
                        ui.close();
                    }
                }
                None => {
                    ui.label(
                        RichText::new("sleeping\u{2026}").size(12.0).color(TEXT_MUTED),
                    );
                }
            }
            let mut auto = t.auto_restore;
            if ui.checkbox(&mut auto, "Restore after reboot").changed() {
                self.send(C2D::SetAutoRestore { id: t.id, auto });
            }
            // SSH only: the auto-reconnect opt-out (ShellCfg field;
            // default ON). Visible entry point per the mouse-first
            // doctrine; hidden against a pre-proto-10 daemon.
            if self.reconnect_supported()
                && matches!(
                    crate::state::shell_family(&t.kind, &t.program, &t.args),
                    crate::state::ShellFamily::Ssh { .. }
                )
            {
                let mut rc = t.shell_cfg.as_ref().is_none_or(|c| c.auto_reconnect);
                if ui.checkbox(&mut rc, "Auto-reconnect").changed() {
                    self.send(C2D::SetAutoReconnect { id: t.id, on: rc });
                }
                // remote-persistence: the opt-out (default ON).
                if self.persist_supported() {
                    let mut keep = t.shell_cfg.as_ref().is_none_or(|c| c.remote_persist);
                    if ui.checkbox(&mut keep, "Keep running when this PC is off").changed() {
                        self.send(C2D::SetRemotePersist { id: t.id, on: keep });
                    }
                }
            }
            // E2: every held session on this tab's host (orphans too).
            if self.persist_answer_supported() && self.reaches_ssh_host(t) && ui.button("Sessions on this host").clicked() {
                self.modal = Some(Modal::RemoteSessions {
                    id: t.id,
                    host: String::new(),
                    list: None,
                    error: String::new(),
                    incomplete: String::new(),
                    confirm_end: None,
                });
                self.send(C2D::RemoteSessions { id: t.id });
                ui.close();
            }
            // remote-persistence Phase 2: the once-per-host question for
            // a typed `ssh host` in this tab, answered from the menu.
            if self.persist_answer_supported() {
                let asked = t.persist.as_ref().filter(|p| !p.ask_host.is_empty() && p.ask_nonce != 0);
                if let Some((host, nonce)) = asked.map(|p| (p.ask_host.clone(), p.ask_nonce)) {
                    if ui
                        .add(
                            egui::Button::new(format!("Keep sessions on {host} running when this PC is off"))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        self.send(C2D::PersistHostAnswer { id: t.id, allow: true, host: host.clone(), nonce });
                        ui.close();
                    }
                    if ui
                        .add(
                            egui::Button::new(format!("Don't ask again for {host}"))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        self.send(C2D::PersistHostAnswer { id: t.id, allow: false, host: host.clone(), nonce });
                        ui.close();
                    }
                }
            }
            ui.separator();
            if ui.button(RichText::new("Delete").color(RED)).clicked() {
                self.modal = Some(Modal::ConfirmDeleteTerminal(t.id));
                ui.close();
            }
    }
}


/// Final-B: the Ungrouped header in the folder rows' own template (a 30px
/// row, the name semibold 13 at the folder names' x, the count right in
/// 11px muted); it used to be an all-caps 11px label of its own grammar.
/// Not a folder: no chevron, no menu. Empty (shown only as a drag's drop
/// band), its name is faint.
fn ungrouped_header(ui: &mut egui::Ui, count: usize) -> Rect {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 30.0), Sense::hover());
    let p = ui.painter();
    let (name, total) = ungrouped_words(count);
    let y = rect.center().y;
    let name_col = if count == 0 { TEXT_FAINT } else { TEXT };
    p.text(Pos2::new(rect.min.x + 24.0, y), Align2::LEFT_CENTER, name, semibold(13.0), name_col);
    if let Some(n) = total {
        p.text(Pos2::new(rect.max.x - 8.0, y), Align2::RIGHT_CENTER, n, FontId::proportional(11.0), TEXT_MUTED);
    }
    rect
}

/// Final-B (pure): the Ungrouped header's words: sentence case like the
/// dashboard's `Ungrouped 2`, and the total a folder row shows.
pub(super) fn ungrouped_words(count: usize) -> (&'static str, Option<String>) {
    ("Ungrouped", (count > 0).then(|| count.to_string()))
}

/// Final-B (pure): the row's one signal bar (its colour and x offset), or
/// none. Waiting (amber) replaces the selection (indigo, at the
/// selection's fade); the two never both paint.
pub(super) fn signal_bar(needs_you: bool, sel_t: f32, tagged: bool) -> Option<(Color32, f32)> {
    let x = if tagged { 4.0 } else { 3.0 };
    if needs_you {
        Some((ATTENTION, x))
    } else if sel_t > 0.0 {
        Some((ACCENT.gamma_multiply(sel_t), x))
    } else {
        None
    }
}

/// Final-B (pure): the footer's service dot. Healthy is quiet chrome in
/// TEXT_MUTED (no status dot is ever green, S1), shown with the footer and
/// lifting under the pointer; unreachable is a signal, full DANGER.
pub(super) fn daemon_dot_colour(connected: bool, hover_t: f32, chrome_t: f32) -> Color32 {
    if connected {
        TEXT_MUTED.gamma_multiply((0.6 + 0.4 * hover_t) * chrome_t)
    } else {
        DANGER
    }
}

/// What a row's block mirror says: the command running now (and since when,
/// unix ms), or — none running — the newest command's failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RowBlocks {
    pub open: Option<(String, u64)>,
    pub last_failed: Option<(i64, String)>,
}

/// Pure: read the newest block. A running command must belong to the
/// CURRENT spawn (an older epoch's open record is a session that died
/// mid-command, not one running now); a failure is S1's own rule
/// (`attention::last_command_failed`), so the red dot and the `exit N` on
/// the second line can never disagree.
pub(super) fn row_blocks_of(recs: &[crate::state::BlockRec], epoch: u32) -> RowBlocks {
    let Some(last) = recs.last() else { return RowBlocks::default() };
    if last.end_off.is_none() {
        let open = (last.epoch == epoch).then(|| (last.cmd.clone(), last.started_ms));
        return RowBlocks { open, last_failed: None };
    }
    let last_failed = attention::last_command_failed(recs, epoch)
        .then(|| (last.exit.unwrap_or(1), last.cmd.clone()));
    RowBlocks { open: None, last_failed }
}

impl App {
    fn row_blocks(&self, id: Uuid) -> RowBlocks {
        self.blocks
            .get(&id)
            .map(|b| row_blocks_of(&b.recs, b.epoch))
            .unwrap_or_default()
    }
}

/// The part of a command line a 180px row can say: the first line, the
/// program's own name instead of its path (`.\scripts\deploy.ps1` →
/// `deploy.ps1`), runs of whitespace collapsed.
pub(super) fn short_cmd(cmd: &str) -> String {
    // Final-B: a secret never reaches the row (`API_SECRET=••• bot.py`).
    let shown = super::display::display_cmd(cmd);
    let line = shown.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    // The program token: a quoted path may hold spaces.
    let (first, rest) = match line.chars().next() {
        Some(q @ ('"' | '\'')) => match line[1..].find(q) {
            Some(end) => (&line[1..1 + end], &line[2 + end..]),
            None => (&line[1..], ""),
        },
        Some(_) => line.split_once(char::is_whitespace).unwrap_or((line, "")),
        None => return String::new(),
    };
    let prog = first.rsplit(['\\', '/']).next().filter(|s| !s.is_empty()).unwrap_or(first);
    let mut out = prog.to_string();
    for w in rest.split_whitespace() {
        out.push(' ');
        out.push_str(w);
    }
    out
}

/// Seconds until `display::span(secs)` next changes (repaint scheduling).
pub(super) fn span_next_tick(secs: u64) -> u64 {
    match secs {
        0..=59 => 1,
        60..=86_399 => 60 - secs % 60,
        _ => 86_400 - secs % 86_400,
    }
}

/// A row's second line, in ONE vocabulary: `lead` is the state word (in its
/// S1 colour, never elided), `body` what the terminal is doing (end-elided),
/// `tail` how long (muted, never elided).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SubLine {
    pub lead: Option<(String, TermState)>,
    pub body: String,
    pub tail: Option<String>,
}

/// Inputs for `sub_line` (all already read off the app).
pub(super) struct SubFacts<'a> {
    pub state: TermState,
    pub blocks: &'a RowBlocks,
    pub now_ms: u64,
    pub quiet_secs: u64,
    pub title: Option<&'a str>,
    /// The command the last service restart stopped here (final-C's
    /// `App::stopped_by_restart`), until a new command starts.
    pub stopped: Option<&'a str>,
}

/// Pure: the live-terminal second line. (Asleep/exited/remote-persistence
/// rows keep their own fixed words; see `terminal_row`.)
///
/// - waiting  → `waiting` (amber) · the command that asks
/// - failed   → `✕ 101` (red) · the command that failed
/// - stopped by the service restart (quiet) → `stopped by restart` · it
/// - a command running (busy or quiet) → the command · elapsed
/// - running, no hooks → the program's title, else `running`
/// - idle     → `idle` (under a minute), `idle 4m` — or the title, `idle 4m`
/// - disconnected → `disconnected`
pub(super) fn sub_line(f: &SubFacts) -> SubLine {
    let open = f.blocks.open.as_ref();
    let elapsed = |started: u64| super::display::span(f.now_ms.saturating_sub(started) / 1000);
    let title = f.title.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string());
    let line = |lead: Option<(String, TermState)>, body: String, tail: Option<String>| SubLine { lead, body, tail };
    match f.state {
        TermState::Disconnected => line(None, "disconnected".into(), None),
        TermState::NeedsYou => line(
            Some(("waiting".into(), TermState::NeedsYou)),
            open.map(|(c, _)| short_cmd(c)).or(title).unwrap_or_default(),
            None,
        ),
        TermState::Failed => {
            let (code, cmd) = f.blocks.last_failed.clone().unwrap_or((1, String::new()));
            line(Some((super::display::exit_mark(code), TermState::Failed)), short_cmd(&cmd), None)
        }
        TermState::Idle if f.stopped.is_some() => line(
            Some(("stopped by restart".into(), TermState::Idle)),
            f.stopped.map(short_cmd).unwrap_or_default(),
            None,
        ),
        _ if open.is_some() => {
            let (cmd, started) = open.expect("checked");
            line(None, short_cmd(cmd), Some(elapsed(*started)))
        }
        TermState::Running | TermState::Busy => line(None, title.unwrap_or_else(|| "running".into()), None),
        _ => {
            let idle = if f.quiet_secs < 60 {
                "idle".to_string()
            } else {
                format!("idle {}", super::display::span(f.quiet_secs))
            };
            match title {
                Some(t) => line(None, t, (f.quiet_secs >= 60).then_some(idle)),
                None => line(None, idle, None),
            }
        }
    }
}

fn is_name_sep(c: char) -> bool {
    matches!(c, '-' | '_' | ' ' | '.' | '/' | '\\' | ':' | '@')
}

/// Pure middle cut to `keep` chars (… included), weighted to the head, with
/// the tail kept to at least 8 chars where it can be, and both cuts snapped
/// to a word boundary within 3 chars so no one-letter shard (`e…h`) is left
/// on either side of the ellipsis.
pub(super) fn middle_cut(s: &str, keep: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n <= keep || keep < 3 {
        return s.to_string();
    }
    let room = keep - 1;
    let mut tail = (room * 2 / 5).max(8.min(room / 2));
    let mut head = room - tail;
    // Head: end just before a separator a few chars back ("prod-bot-2-eu").
    if let Some(k) = (head.saturating_sub(3)..head).rev().find(|&k| k > 0 && is_name_sep(chars[k])) {
        head = k;
    }
    // Tail: start just after a separator a few chars in ("long-name").
    let t0 = n - tail;
    if let Some(k) = (t0..(t0 + 3).min(n - 1)).find(|&k| is_name_sep(chars[k])) {
        tail = n - (k + 1);
    }
    let shard = |w: &str| w.chars().count() == 1 && !w.chars().all(|c| c.is_ascii_digit());
    // Head: never end on a separator or on a one-letter word fragment.
    let mut h: String = chars[..head].iter().collect();
    loop {
        while h.ends_with(is_name_sep) {
            h.pop();
        }
        match h.rfind(is_name_sep) {
            Some(i) if shard(&h[i + 1..]) => h.truncate(i),
            _ => break,
        }
    }
    // Tail: the same rule at its start (`…a-long-name` → `…long-name`).
    let mut t: &str = &s[s.char_indices().nth(n - tail).map_or(s.len(), |(i, _)| i)..];
    loop {
        t = t.trim_start_matches(is_name_sep);
        match t.find(is_name_sep) {
            Some(i) if shard(&t[..i]) => t = &t[i..],
            _ => break,
        }
    }
    format!("{h}\u{2026}{t}")
}

/// Pure end cut to `keep` chars (… included): at a word boundary when one
/// is within 6 chars back (`Production servers…`, not `…servers an…`),
/// never leaving a dangling separator.
pub(super) fn end_cut(s: &str, keep: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= keep || keep < 2 {
        return s.to_string();
    }
    let mut cut = keep - 1;
    if !is_name_sep(chars[cut]) {
        if let Some(k) = (cut.saturating_sub(6)..cut).rev().find(|&k| k > 0 && is_name_sep(chars[k])) {
            cut = k;
        }
    }
    let mut out: String = chars[..cut].iter().collect();
    while out.ends_with(|c: char| c.is_whitespace() || is_name_sep(c)) {
        out.pop();
    }
    out.push('\u{2026}');
    out
}

/// Fit `s` within `budget` px with `cut` (middle for terminal names, end for
/// folder names, commands and titles). Unchanged when it already fits.
pub(super) fn fit_px(
    painter: &egui::Painter,
    s: &str,
    font: &FontId,
    budget: f32,
    cut: fn(&str, usize) -> String,
) -> String {
    let w = |t: &str| painter.layout_no_wrap(t.to_string(), font.clone(), Color32::WHITE).size().x;
    let full = w(s);
    if full <= budget {
        return s.to_string();
    }
    let total = s.chars().count();
    let mut keep = (((budget / full.max(1.0)) * total as f32).floor() as usize + 1).min(total);
    loop {
        let cand = cut(s, keep.max(3));
        if keep <= 3 || w(&cand) <= budget {
            return cand;
        }
        keep -= 1;
    }
}

/// A name's monogram candidates, best first: the first word's initial with
/// the first number in the name (`prod-bot-2-eu-…` → P2), then with the last
/// word's initial (`build-box` → BB), then the first word's
/// initial with each other word's, then with each later letter of the first
/// word (`deploy` → De, Dp, …).
fn monogram_candidates(name: &str) -> Vec<String> {
    let words: Vec<Vec<char>> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().collect())
        .collect();
    let Some(first) = words.first() else { return vec!["\u{b7}".into()] };
    let up = |c: char| c.to_uppercase().collect::<String>();
    let a = up(first[0]);
    let mut out = Vec::new();
    if words.len() >= 2 {
        // A number names the instance (`prod-bot-2-eu-…` → P2): it wins
        // over the last word.
        if let Some(d) = words[1..].iter().find(|w| w[0].is_ascii_digit()) {
            out.push(format!("{a}{}", d[0]));
        }
        out.push(format!("{a}{}", up(words[words.len() - 1][0])));
        for w in &words[1..words.len() - 1] {
            out.push(format!("{a}{}", up(w[0])));
        }
    }
    for &c in &first[1..] {
        out.push(format!("{a}{}", c.to_lowercase()));
    }
    if out.is_empty() {
        out.push(a);
    }
    out
}

/// Pure: one monogram per name, in rail order, each the best candidate no
/// earlier row took (a collision falls back to the first candidate).
pub(super) fn assign_monograms<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    names
        .into_iter()
        .map(|n| {
            let cands = monogram_candidates(n);
            let pick = cands
                .iter()
                .find(|c| !used.contains(c.as_str()))
                .unwrap_or(&cands[0])
                .clone();
            used.insert(pick.clone());
            pick
        })
        .collect()
}

// Rail geometry pins (collapsed-rail layout fix). egui lays the rail out at
// runtime, so these pin the arithmetic the layout relies on: every centered
// element must fit the 44px column, and header glyphs must share the dot
// rows' center axis. RAIL_W is the real constant (rail_peek::RAIL_W); the
// literals mirror sidebar()'s Margin::same(4) rail body and
// icons::footer_glyph (18px).

/// L: the dead row's one restart entry in the context menu — "Retry here"
/// where a held session offers a retry (E1), "Restore" otherwise. Both send
/// the same `RestartTerminal`: one entry, never both.
/// The row's ↻ glyph tooltip: an asleep row WAKES (the same
/// `RestartTerminal`, the context menu's "Wake"); a dead one restores (or
/// retries here, see `dead_restart_label`). It said "Restore" on asleep rows.
pub(crate) fn row_revive_label(presented: PresentedStatus, retry: bool, persist_supported: bool) -> &'static str {
    if presented == PresentedStatus::Asleep {
        "Wake"
    } else {
        dead_restart_label(TermStatus::Dead, retry, persist_supported)
    }
}

pub(crate) fn dead_restart_label(status: TermStatus, retry: bool, persist_supported: bool) -> &'static str {
    if status == TermStatus::Dead && persist_supported && retry {
        "Retry here"
    } else {
        "Restore"
    }
}
/// S4 (no half-cut rows): a scrolled list's rows fade into the surface at
/// the edge they are cut by, instead of being sliced mid-glyph against the
/// titlebar or the footer. Pure strengths (0..1) for the top and bottom
/// fades: each ramps in over its first `SCROLL_FADE_H` of hidden content,
/// so an unscrollable list (or one at its end) gets none on that side.
pub(super) fn scroll_fade_strengths(offset_y: f32, content_h: f32, viewport_h: f32) -> (f32, f32) {
    let below = content_h - offset_y - viewport_h;
    (
        (offset_y / SCROLL_FADE_H).clamp(0.0, 1.0),
        (below / SCROLL_FADE_H).clamp(0.0, 1.0),
    )
}

const SCROLL_FADE_H: f32 = 18.0;

fn paint_scroll_fades<R>(painter: &egui::Painter, out: &egui::scroll_area::ScrollAreaOutput<R>, bg: Color32) {
    let vp = out.inner_rect;
    let (top, bottom) = scroll_fade_strengths(out.state.offset.y, out.content_size.y, vp.height());
    let band = |y0: f32, y1: f32, a0: f32, a1: f32| {
        let mut mesh = egui::Mesh::default();
        for (y, a) in [(y0, a0), (y1, a1)] {
            mesh.colored_vertex(Pos2::new(vp.min.x, y), bg.gamma_multiply(a));
            mesh.colored_vertex(Pos2::new(vp.max.x, y), bg.gamma_multiply(a));
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 3, 2);
        painter.add(egui::Shape::mesh(mesh));
    };
    if top > 0.0 {
        band(vp.min.y, vp.min.y + SCROLL_FADE_H, top, 0.0);
    }
    if bottom > 0.0 {
        band(vp.max.y - SCROLL_FADE_H, vp.max.y, 0.0, bottom);
    }
}

/// Pure: a folder row's right slot — ALWAYS the member total, with the
/// asleep count (moon) beside it only when some member sleeps. (It used to
/// swap the total for the asleep count, so `Build ☾ 1` read as one terminal.)
pub(super) fn folder_badge(count: usize, asleep_n: usize) -> (String, Option<String>) {
    (count.to_string(), (asleep_n > 0).then(|| asleep_n.to_string()))
}

#[cfg(test)]
mod row_vocabulary {
    use super::*;
    use crate::state::BlockRec;

    fn rec(epoch: u32, cmd: &str, end: Option<u64>, exit: Option<i64>) -> BlockRec {
        BlockRec {
            epoch,
            n: 0,
            cmd: cmd.into(),
            cwd: None,
            exit,
            started_ms: 1_000_000,
            ended_ms: end,
            start_off: 0,
            end_off: end,
            truncated: false,
            shell: 0,
        }
    }

    fn facts<'a>(state: TermState, blocks: &'a RowBlocks, quiet: u64, title: Option<&'a str>) -> SubFacts<'a> {
        SubFacts { state, blocks, now_ms: 1_042_000, quiet_secs: quiet, title, stopped: None }
    }

    fn text(l: &SubLine) -> String {
        let mut s = l.lead.as_ref().map(|(w, _)| format!("{w} \u{b7} ")).unwrap_or_default();
        s.push_str(&l.body);
        if let Some(t) = &l.tail {
            s.push_str(&format!(" \u{b7} {t}"));
        }
        s
    }

    /// The judges' "11s": an idle row must say it is idle, never a bare
    /// duration that reads like a running timer.
    #[test]
    fn an_idle_row_says_idle_never_a_bare_duration() {
        let none = RowBlocks::default();
        assert_eq!(text(&sub_line(&facts(TermState::Idle, &none, 11, None))), "idle");
        assert_eq!(text(&sub_line(&facts(TermState::Idle, &none, 125, None))), "idle 2m");
        for q in [0, 9, 10, 11, 59, 60, 3600, 90_000] {
            let l = sub_line(&facts(TermState::Idle, &none, q, None));
            let bare = l.body.chars().next().is_some_and(|c| c.is_ascii_digit());
            assert!(!bare, "bare duration {:?} at {q}s", l.body);
        }
        // A titled idle program keeps its title; the age says "idle".
        let l = sub_line(&facts(TermState::Idle, &none, 300, Some("vim notes.md")));
        assert_eq!(text(&l), "vim notes.md \u{b7} idle 5m");
    }

    #[test]
    fn a_running_command_names_itself_and_its_elapsed_time() {
        let b = RowBlocks { open: Some((r".\scripts\watch-health.ps1 -Interval 1".into(), 1_000_000)), last_failed: None };
        // Busy or momentarily quiet, it is the same running command.
        for st in [TermState::Running, TermState::Busy, TermState::Idle] {
            assert_eq!(text(&sub_line(&facts(st, &b, 0, None))), "watch-health.ps1 -Interval 1 \u{b7} 42s");
        }
        // No hooks (ssh, a TUI): the title, else the plain word.
        let none = RowBlocks::default();
        assert_eq!(text(&sub_line(&facts(TermState::Running, &none, 0, None))), "running");
        assert_eq!(text(&sub_line(&facts(TermState::Running, &none, 0, Some("htop")))), "htop");
    }

    #[test]
    fn waiting_and_failed_lead_with_their_state_word_in_its_colour() {
        let b = RowBlocks { open: Some((r".\scripts\deploy.ps1".into(), 1_000_000)), last_failed: None };
        let l = sub_line(&facts(TermState::NeedsYou, &b, 30, None));
        assert_eq!(l.lead, Some(("waiting".into(), TermState::NeedsYou)));
        assert_eq!(l.body, "deploy.ps1");
        let f = RowBlocks { open: None, last_failed: Some((101, r".\scripts\test.ps1".into())) };
        let l = sub_line(&facts(TermState::Failed, &f, 30, None));
        assert_eq!(l.lead, Some(("\u{2715} 101".into(), TermState::Failed)));
        assert_eq!(l.body, "test.ps1");
        assert_eq!(TermState::Failed.colour(), DANGER);
        assert_eq!(TermState::NeedsYou.colour(), ATTENTION);
        assert_eq!(text(&sub_line(&facts(TermState::Disconnected, &b, 30, None))), "disconnected");
    }

    #[test]
    fn the_block_mirror_reads_the_current_spawn_only() {
        let open = [rec(2, "ok", Some(5), Some(0)), rec(2, "cargo build", None, None)];
        assert_eq!(row_blocks_of(&open, 2).open, Some(("cargo build".into(), 1_000_000)));
        // A previous spawn's never-closed command is not running now.
        assert_eq!(row_blocks_of(&open, 3), RowBlocks::default());
        let failed = [rec(2, "test", Some(9), Some(101))];
        assert_eq!(row_blocks_of(&failed, 2).last_failed, Some((101, "test".into())));
        // Success, Ctrl+C (both platforms) and an unknown exit are not failures.
        for e in [Some(0), Some(130), Some(0xC000_013A), Some(-1_073_741_510), None] {
            assert_eq!(row_blocks_of(&[rec(2, "x", Some(9), e)], 2).last_failed, None, "{e:?}");
        }
        // Only the NEWEST command counts: a later success clears the red.
        let fixed = [rec(2, "test", Some(9), Some(1)), rec(2, "test", Some(12), Some(0))];
        assert_eq!(row_blocks_of(&fixed, 2), RowBlocks::default());
    }

    #[test]
    fn short_cmd_keeps_the_program_name_not_its_path() {
        assert_eq!(short_cmd(r".\scripts\deploy.ps1"), "deploy.ps1");
        assert_eq!(short_cmd("./run.sh  --fast\n second line"), "run.sh --fast");
        assert_eq!(short_cmd(r#""C:\Program Files\Git\bin\git.exe" status"#), "git.exe status");
        assert_eq!(short_cmd("IS_SANDBOX=1 claude"), "IS_SANDBOX=1 claude");
        assert_eq!(short_cmd("   "), "");
    }

    #[test]
    fn spans_are_compact_and_tick_on_their_boundary() {
        assert_eq!(super::display::span(42), "42s");
        assert_eq!(super::display::span(125), "2m");
        assert_eq!(super::display::span(3600), "1h");
        assert_eq!(super::display::span(3600 + 5 * 60 + 9), "1h 5m");
        assert_eq!(super::display::span(3 * 86_400 + 7), "3d");
        assert_eq!(span_next_tick(42), 1);
        assert_eq!(span_next_tick(125), 55);
    }

    /// No one-letter shard either side of the ellipsis (`prod-bot-2-e…h-a-
    /// long-name`), at least 8 trailing chars kept, and never over budget.
    #[test]
    fn middle_cut_snaps_to_word_boundaries() {
        let s = "prod-bot-2-eu-west-staging-replica-with-a-long-name";
        for keep in 12..s.len() {
            let c = middle_cut(s, keep);
            assert!(c.chars().count() <= keep, "{c} over {keep}");
            let (h, t) = c.split_once('\u{2026}').expect("cut");
            let h_last = h.rsplit(is_name_sep).next().unwrap();
            let t_first = t.split(is_name_sep).next().unwrap();
            // A lone digit is a whole word (`prod-bot-2`), not a shard.
            let whole = |w: &str| w.chars().count() >= 2 || w.chars().all(|c| c.is_ascii_digit());
            assert!(whole(h_last), "head shard in {c}");
            assert!(whole(t_first), "tail shard in {c}");
            assert!(!h.ends_with(is_name_sep) && !t.starts_with(is_name_sep), "{c}");
            if keep >= 20 {
                assert!(t.chars().count() >= 8, "tail too short in {c}");
            }
        }
        assert_eq!(middle_cut("short", 10), "short");
    }

    /// Folder names are prose: cut at the end, never in the middle.
    #[test]
    fn end_cut_keeps_the_start_of_prose() {
        let s = "Production servers and the staging fleet";
        // 22 chars would end "…servers an": the cut steps back to the word.
        assert_eq!(end_cut(s, 22), "Production servers\u{2026}");
        assert_eq!(end_cut(s, 23), "Production servers and\u{2026}");
        for keep in 4..s.len() {
            let c = end_cut(s, keep);
            assert!(c.chars().count() <= keep && c.ends_with('\u{2026}'), "{c}");
        }
        assert_eq!(end_cut("Build", 20), "Build");
    }

    #[test]
    fn rail_monograms_are_readable_and_distinct() {
        let names = [
            "build-box",
            "build-box-nightly",
            "prod-bot-1",
            "prod-bot-2-eu-west-staging-replica-with-a-long-name",
            "deploy",
            "dev",
            "scratch",
        ];
        let m = assign_monograms(names);
        assert_eq!(m, ["BB", "BN", "P1", "P2", "De", "Dv", "Sc"]);
        let set: std::collections::HashSet<_> = m.iter().collect();
        assert_eq!(set.len(), m.len(), "every rail item tells itself apart");
        assert_eq!(assign_monograms(["", "\u{2014}"]), ["\u{b7}", "\u{b7}"]);
        assert_eq!(assign_monograms(["root@db1"]), ["RD"]);
    }

    /// The rail footer's daemon dot sits on the expanded footer's line
    /// (it was 6pt lower, crowding the window's bottom edge), and the two
    /// footers no longer share one egui panel id (`sidebar-rail-footer`).
    #[test]
    fn rail_footer_dot_shares_the_footer_line() {
        let expanded = TREE_MARGIN.bottom as f32 + FOOTER_MARGIN.bottom as f32 + FOOTER_ROW_H / 2.0;
        let rail = RAIL_MARGIN as f32 + RAIL_FOOTER_BOTTOM as f32 + FOOTER_ROW_H / 2.0;
        assert_eq!(expanded, rail);
    }

    /// S4: the fades appear only where rows are really cut off.
    #[test]
    fn scroll_fades_only_where_rows_are_hidden() {
        assert_eq!(scroll_fade_strengths(0.0, 300.0, 500.0), (0.0, 0.0), "fits: no fade");
        assert_eq!(scroll_fade_strengths(0.0, 900.0, 500.0), (0.0, 1.0), "top of a long list");
        assert_eq!(scroll_fade_strengths(200.0, 900.0, 500.0), (1.0, 1.0), "mid-scroll");
        assert_eq!(scroll_fade_strengths(400.0, 900.0, 500.0), (1.0, 0.0), "at the end");
        let (t, b) = scroll_fade_strengths(4.0, 900.0, 500.0);
        assert!(t > 0.0 && t < 1.0 && b == 1.0, "ramps in, no pop");
    }

    /// Final-B: one bar slot. A selected waiting row paints ONE amber bar
    /// (no indigo beside it), at the same x as a selected row's indigo.
    #[test]
    fn waiting_and_selected_share_one_bar_slot() {
        let (c, x) = signal_bar(true, 1.0, false).expect("waiting shows");
        assert_eq!(c, ATTENTION);
        let (c2, x2) = signal_bar(false, 1.0, false).expect("selected shows");
        assert_eq!(c2, ACCENT);
        assert_eq!(x, x2, "one x column");
        assert_eq!(signal_bar(true, 0.0, false).map(|b| b.0), Some(ATTENTION));
        assert_eq!(signal_bar(false, 0.0, true), None);
        assert_eq!(signal_bar(true, 1.0, true).map(|b| b.1), Some(4.0), "clears a tag");
    }

    /// Final-B: the healthy footer dot is chrome grey, never green.
    #[test]
    fn healthy_footer_dot_is_not_green() {
        for t in [0.0, 0.5, 1.0] {
            let c = daemon_dot_colour(true, t, 1.0);
            assert_ne!(c, SUCCESS);
            assert!(c.g() <= c.r().max(c.b()), "no green cast: {c:?}");
        }
        assert_eq!(daemon_dot_colour(true, 1.0, 1.0), TEXT_MUTED, "hovered: the chrome grey itself");
        assert_eq!(daemon_dot_colour(false, 0.0, 0.0), DANGER, "a down link always shows");
        assert_eq!(daemon_dot_colour(true, 0.0, 0.0).a(), 0, "healthy hides with the footer");
    }

    #[test]
    fn ungrouped_header_reads_like_a_folder() {
        assert_eq!(ungrouped_words(2), ("Ungrouped", Some("2".into())));
        assert_eq!(ungrouped_words(0), ("Ungrouped", None));
    }

    /// Final-B: a secret on a row's second line is masked; the stopped-by-
    /// restart line names what stopped.
    #[test]
    fn the_row_masks_secrets_and_names_a_stopped_command() {
        let b = RowBlocks { open: Some(("API_SECRET=abc123 python3 bot.py".into(), 1_000_000)), last_failed: None };
        let l = sub_line(&facts(TermState::Busy, &b, 0, None));
        assert_eq!(l.body, "API_SECRET=\u{2022}\u{2022}\u{2022} python3 bot.py");
        let none = RowBlocks::default();
        let mut f = facts(TermState::Idle, &none, 300, None);
        f.stopped = Some(r".\scripts\watch-health.ps1");
        assert_eq!(text(&sub_line(&f)), "stopped by restart \u{b7} watch-health.ps1");
    }

    #[test]
    fn a_folder_always_shows_its_total() {
        assert_eq!(folder_badge(2, 1), ("2".into(), Some("1".into())));
        assert_eq!(folder_badge(3, 0), ("3".into(), None));
    }
}

#[cfg(test)]
mod rail_layout_pins {
    /// L: a dead held row whose session offers a retry shows ONE restart
    /// entry, named for it; any other dead row shows "Restore".
    #[test]
    fn a_dead_row_offers_one_restart_entry() {
        use super::{dead_restart_label, TermStatus};
        assert_eq!(dead_restart_label(TermStatus::Dead, false, true), "Restore");
        assert_eq!(dead_restart_label(TermStatus::Dead, true, true), "Retry here");
        assert_eq!(dead_restart_label(TermStatus::Dead, true, false), "Restore", "an older service: the plain entry");
    }

    /// An asleep row's ↻ wakes it, and says so.
    #[test]
    fn an_asleep_row_offers_wake_not_restore() {
        use super::{row_revive_label, PresentedStatus};
        assert_eq!(row_revive_label(PresentedStatus::Asleep, false, true), "Wake");
        assert_eq!(row_revive_label(PresentedStatus::Asleep, true, true), "Wake");
        assert_eq!(row_revive_label(PresentedStatus::Dead, false, true), "Restore");
        assert_eq!(row_revive_label(PresentedStatus::Dead, true, true), "Retry here");
    }

    /// A folded folder carries its hidden members' signals (NeedsYou over
    /// unread); an open folder never does — its rows show their own.
    #[test]
    fn folded_folder_keeps_member_signals_visible() {
        use super::{folder_signal, FolderSignal};
        assert_eq!(folder_signal(true, true, true), FolderSignal::NeedsYou);
        assert_eq!(folder_signal(true, true, false), FolderSignal::NeedsYou);
        assert_eq!(folder_signal(true, false, true), FolderSignal::Unread);
        assert_eq!(folder_signal(true, false, false), FolderSignal::None);
        for (n, u) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(folder_signal(false, n, u), FolderSignal::None);
        }
    }

    /// The animated chevron lands exactly on the two static glyphs it
    /// replaced: right-pointing folded, down-pointing open.
    #[test]
    fn chevron_turns_between_the_static_glyphs() {
        use super::chevron_points;
        use egui::{Pos2, Vec2};
        let c = Pos2::new(12.0, 15.0);
        let near = |a: [Pos2; 3], b: [(f32, f32); 3]| {
            a.iter()
                .zip(b)
                .all(|(p, (x, y))| (*p - (c + Vec2::new(x, y))).length() < 1e-4)
        };
        assert!(near(chevron_points(c, 0.0), [(-2.0, -4.0), (3.0, 0.0), (-2.0, 4.0)]));
        assert!(near(chevron_points(c, 1.0), [(4.0, -2.0), (0.0, 3.0), (-4.0, -2.0)]));
        // Mid-turn it is a rigid rotation: arm lengths never change.
        let m = chevron_points(c, 0.5);
        assert!(((m[0] - m[1]).length() - Vec2::new(5.0, 4.0).length()).abs() < 1e-4);
        // Out-of-range animation values clamp instead of over-rotating.
        assert_eq!(chevron_points(c, 1.7), chevron_points(c, 1.0));
    }

    use super::rail_peek::RAIL_W;
    const RAIL_MARGIN: f32 = 4.0;
    const GLYPH: f32 = 18.0;
    const DOT_ROW_H: f32 = 28.0;

    /// A centered 18px glyph fits the rail's inner span with room to spare —
    /// no clipping at the 44px width regardless of DPI scale (egui units are
    /// logical points; the proportions hold at any pixels_per_point).
    #[test]
    fn rail_glyph_fits_one_column() {
        let inner = RAIL_W - 2.0 * RAIL_MARGIN;
        assert!(GLYPH <= inner, "18px glyph must fit {inner}px inner rail");
    }

    /// Centered header glyphs and full-width dot rows share one axis: the
    /// center of a centered glyph equals the center of a full-width row.
    #[test]
    fn rail_header_and_dots_share_center_axis() {
        let inner = RAIL_W - 2.0 * RAIL_MARGIN;
        let glyph_center = RAIL_MARGIN + (inner - GLYPH) / 2.0 + GLYPH / 2.0;
        let dot_center = RAIL_MARGIN + inner / 2.0;
        assert!((glyph_center - dot_center).abs() < f32::EPSILON);
        // And the dot row is tall enough to host its 7px-radius halo dot.
        let row_h = DOT_ROW_H;
        let halo_d = 2.0 * 7.0;
        assert!(row_h >= halo_d, "28px row must host a 14px halo");
    }
}
