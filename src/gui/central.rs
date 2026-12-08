//! Central area: terminal card, dashboard, empty state. Zero-behavior
//! split from gui/mod.rs.

use super::*;

/// Sleep-freeze: whether the grid gets the asleep dim wash. Asleep proper
/// AND the sub-second Sleeping transient (dimming starts at the click —
/// feedback); Running/Dead grids are never washed (a dead terminal reads as
/// "restorable history", not "shelved").
pub(super) fn asleep_wash(p: PresentedStatus) -> bool {
    matches!(p, PresentedStatus::Asleep | PresentedStatus::Sleeping)
}

/// egui temp-data key: whether the dashboard's Esc accelerator was blocked
/// LAST frame (an overlay, a rename or a focused field was up). An Esc that
/// just closed one of those must not also leave the dashboard.
const DASH_ESC_BLOCKED: &str = "dashboard-esc-blocked";

/// Dashboard card text inset, left and right (px).
const CARD_PAD_X: f32 = 16.0;

/// Dashboard card geometry (r3-06): the header row's height (dot + name),
/// one small text line (meta / title), the card's bottom padding, the
/// preview's mono size, and the rows one card's preview may show at most /
/// at least when the viewport is shared out.
const CARD_HEAD_H: f32 = 36.0;
const CARD_LINE_H: f32 = 14.0;
const CARD_PAD_B: f32 = 12.0;
const PREVIEW_PT: f32 = 12.0;
const PREVIEW_ROWS_MIN: usize = 4;
const PREVIEW_ROWS_MAX: usize = 12;
/// A card's floor: a header and one line — and room for its corner button
/// (Wake / Restore) when it has one.
const CARD_MIN_H: f32 = 64.0;
const CARD_MIN_H_ACTION: f32 = 88.0;
/// Folder group header above its cards (all-terminals view).
const GROUP_HEAD_H: f32 = 30.0;

/// S1 ADAPTER (r3-06). Section 04 owns the one status API — `gui::attention`
/// (`TermState`, `paint_state_dot`) plus `App::term_state` / `App::asking` /
/// `App::daemon_down`. This module mirrors that exact shape over the pre-S1
/// sources so the dashboard is written against it today. INTEGRATION: delete
/// this module and the `impl App` block marked "S1 ADAPTER" below, and import
/// `super::attention::{TermState, paint_state_dot}` instead — the duplicate
/// `App` methods refuse to compile until that is done.
mod s1_adapter {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum TermState {
        Running,
        NeedsYou,
        Failed,
        Idle,
        Asleep,
        Exited,
        Disconnected,
    }

    impl TermState {
        pub(crate) fn colour(self) -> Color32 {
            match self {
                TermState::Running => ACCENT,
                TermState::NeedsYou => ATTENTION,
                TermState::Failed => DANGER,
                TermState::Idle | TermState::Asleep | TermState::Exited => TEXT_MUTED,
                TermState::Disconnected => TEXT_FAINT,
            }
        }

        pub(crate) fn word(self) -> &'static str {
            match self {
                TermState::Running => "running",
                TermState::NeedsYou => "waiting",
                TermState::Failed => "failed",
                TermState::Idle => "idle",
                TermState::Asleep => "asleep",
                TermState::Exited => "exited",
                TermState::Disconnected => "disconnected",
            }
        }
    }

    /// One dot painter for every surface (04's grammar): halo on Running
    /// (pulsing) and NeedsYou, a moon for Asleep (`bg` = the fill under it),
    /// a hollow ring for Exited, a dotted faint ring for Disconnected.
    pub(crate) fn paint_state_dot(p: &egui::Painter, c: Pos2, r: f32, s: TermState, bg: Color32, time: f64) {
        match s {
            TermState::Running => {
                let pulse = 0.75 + 0.25 * (time as f32 * std::f32::consts::TAU).sin();
                p.circle_filled(c, r * 1.5, ACCENT.gamma_multiply(0.20 * pulse));
                p.circle_filled(c, r, ACCENT.gamma_multiply(pulse));
            }
            TermState::NeedsYou => {
                p.circle_filled(c, r * 1.5, ATTENTION.gamma_multiply(0.22));
                p.circle_filled(c, r, ATTENTION);
            }
            TermState::Failed | TermState::Idle => p.circle_filled(c, r, s.colour()),
            TermState::Asleep => draw_moon(p, c, r + 0.5, s.colour(), bg),
            TermState::Exited => p.circle_stroke(c, r - 0.5, Stroke::new(1.5, s.colour())),
            TermState::Disconnected => {
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::TAU / 8.0;
                    p.circle_filled(c + Vec2::angled(a) * (r - 0.5), 0.8, s.colour());
                }
            }
        }
    }

    /// The adapter's derivation, 04's precedence: Asleep > Disconnected >
    /// Exited > NeedsYou > Running > Failed > Idle.
    pub(crate) fn derive(
        act: Activity,
        disconnected: bool,
        asking: bool,
        failed: bool,
    ) -> TermState {
        match act {
            Activity::Asleep => TermState::Asleep,
            _ if disconnected => TermState::Disconnected,
            Activity::Dead => TermState::Exited,
            Activity::NeedsYou => TermState::NeedsYou,
            _ if asking => TermState::NeedsYou,
            Activity::Working => TermState::Running,
            Activity::Idle if failed => TermState::Failed,
            Activity::Idle => TermState::Idle,
        }
    }
}
use s1_adapter::{paint_state_dot, TermState};

/// S1 "failed": the newest block closed non-zero — and not because the
/// user stopped it (130 = SIGINT under bash, 0xC000013A = Ctrl+C under
/// Windows).
pub(super) fn failed_not_interrupted(closed: bool, exit: Option<i64>) -> bool {
    failure_code(closed, exit).is_some_and(|e| e != 130 && e != -1073741510 && e != 0xC000013A)
}

/// The card header's chip for a program asking right now (r3-06): what it
/// wants, in one word or two — the lane says the long form.
pub(super) fn asking_chip(p: Option<&prompt_detect::Prompt>) -> &'static str {
    match p.map(|p| p.kind) {
        Some(prompt_detect::PromptKind::Secret) => "password",
        Some(prompt_detect::PromptKind::HostKey) => "host key",
        Some(prompt_detect::PromptKind::AnyKey) => "press a key",
        Some(_) => "asking",
        None => TermState::NeedsYou.word(),
    }
}

/// How many preview rows each card may show (r3-06): the viewport shared
/// out over the grid's rows of cards (a short dashboard grows its previews
/// instead of leaving 40% of the screen empty; a long one scrolls with
/// readable cards), within [PREVIEW_ROWS_MIN, PREVIEW_ROWS_MAX].
pub(super) fn preview_cap(view_h: f32, grid_rows: usize, headers: usize, gap: f32, row_h: f32) -> usize {
    if grid_rows == 0 || row_h <= 0.0 {
        return PREVIEW_ROWS_MIN;
    }
    let per = (view_h - gap - headers as f32 * GROUP_HEAD_H) / grid_rows as f32 - gap;
    // The chrome above a preview (header + meta line + breath) and below it.
    let chrome = CARD_HEAD_H + CARD_LINE_H + 4.0 + CARD_PAD_B;
    (((per - chrome) / row_h).floor().max(0.0) as usize).clamp(PREVIEW_ROWS_MIN, PREVIEW_ROWS_MAX)
}

/// A card's natural height (r3-06): its header, its text lines, its preview
/// rows and its bottom padding — never below the floor (taller when it
/// carries a corner button). A grid row takes its tallest card's height.
pub(super) fn card_content_h(text_lines: usize, preview_rows: usize, row_h: f32, action: bool) -> f32 {
    let top = (CARD_HEAD_H + text_lines as f32 * CARD_LINE_H + 4.0).max(CARD_HEAD_H + CARD_LINE_H + 4.0);
    let h = if preview_rows == 0 {
        CARD_HEAD_H + text_lines as f32 * CARD_LINE_H + CARD_PAD_B
    } else {
        top + preview_rows as f32 * row_h + CARD_PAD_B
    };
    h.max(if action { CARD_MIN_H_ACTION } else { CARD_MIN_H }).ceil()
}

/// A preview row cut to the card's width in cells (r3-06): runs are kept
/// whole up to the cut, the cut one ends in `…` (its own colour). A command
/// row's budget leaves room for its `❯ `.
pub(super) fn clip_preview_row(row: &PreviewRow, max: usize) -> PreviewRow {
    match row {
        PreviewRow::Command(c) => PreviewRow::Command(clip_preview_line(c, max.saturating_sub(2))),
        PreviewRow::Text(runs) => {
            let total: usize = runs.iter().map(|r| r.0.chars().count()).sum();
            if total <= max {
                return row.clone();
            }
            let mut left = max.saturating_sub(1);
            let mut out: Vec<(String, Option<Color32>)> = Vec::new();
            for (s, c) in runs {
                if left == 0 {
                    break;
                }
                let n = s.chars().count();
                if n <= left {
                    out.push((s.clone(), *c));
                    left -= n;
                } else {
                    out.push((s.chars().take(left).collect(), *c));
                    left = 0;
                }
            }
            if max > 0 {
                match out.last_mut() {
                    Some(r) => r.0.push('\u{2026}'),
                    None => out.push(("\u{2026}".to_string(), None)),
                }
            }
            PreviewRow::Text(out)
        }
    }
}

/// The preview's text tone for plain (default-foreground) output: a step
/// above TEXT_MUTED so six rows of mono read at a glance (AA on SURFACE).
fn preview_plain() -> Color32 {
    lerp_col(TEXT_MUTED, TEXT_SECONDARY, 0.5)
}

/// The preview as one layout job (r3-06): output in its own colours (plain
/// output in the card's tone), command rows as the main view's `❯ cmd`.
pub(super) fn preview_job(rows: &[PreviewRow], font: &FontId) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let fmt = |c: Color32| egui::TextFormat::simple(font.clone(), c);
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            job.append("\n", 0.0, fmt(preview_plain()));
        }
        match row {
            PreviewRow::Command(c) => {
                job.append("\u{276f} ", 0.0, fmt(ACCENT));
                job.append(c, 0.0, fmt(TEXT_SECONDARY));
            }
            PreviewRow::Text(runs) => {
                for (s, c) in runs {
                    job.append(s, 0.0, fmt(c.unwrap_or_else(preview_plain)));
                }
            }
        }
    }
    job
}

/// Whether an OSC window title says anything. Shells that never set one
/// leave conhost's default, the program's own path
/// (`C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe`): a card
/// line of pure noise, painted brighter than the meta line above it.
pub(super) fn informative_title(t: &str) -> bool {
    let t = t.trim();
    if t.is_empty() {
        return false;
    }
    let is_exe = t.to_ascii_lowercase().ends_with(".exe");
    !(is_exe && (t.contains('\\') || t.contains('/') || !t.contains(' ')))
}

/// A command / title flattened to one line (a multi-line composer command
/// used to paint 2–3 rows over the card's title and preview).
pub(super) fn one_line(s: &str) -> String {
    s.split(['\r', '\n'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The exit code a dashboard card shows as a failure chip: only for a
/// CLOSED block that exited non-zero. A running block, a success or an
/// unknown exit shows nothing.
pub(super) fn failure_code(closed: bool, exit: Option<i64>) -> Option<i64> {
    exit.filter(|&e| closed && e != 0)
}

/// Does a plain click on a dead terminal's grid relaunch it (dead-relaunch
/// fix a)? Only a click that is about nothing else (r2-09): one on a block
/// toolbar button (`chrome_action` — Copy output / Run again) is that
/// button's, and one whose press dismissed an overlay or a menu, or cleared a
/// selection (`press_clean` false), was that gesture. Each of those used to
/// restart the dead session as a side effect — right as the user was copying
/// its crash output or closing a popup over it.
pub(super) fn relaunch_on_click(
    dead_plain: bool,
    plain_mods: bool,
    press_clean: bool,
    chrome_action: bool,
) -> bool {
    dead_plain && plain_mods && press_clean && !chrome_action
}

/// r2-09 (integrated, Neon #1): the terminal's open nested-shell chain
/// crossed to another machine — one of its openers is a typed interactive
/// `ssh host` (`tracker::typed_ssh_argv`). A `sudo su` alone stays local.
pub(super) fn nested_chain_is_remote(chain: Option<&crate::state::NestedChain>) -> bool {
    chain.is_some_and(|c| c.cmds.iter().any(|cmd| crate::daemon::tracker::typed_ssh_argv(cmd).is_some()))
}

/// How many preview rows fit between `top` and `bottom` at `row_h` each,
/// capped at `max` and never below one.
pub(super) fn preview_rows_fit(top: f32, bottom: f32, row_h: f32, max: usize) -> usize {
    if row_h <= 0.0 {
        return max.max(1);
    }
    (((bottom - top) / row_h).floor().max(1.0) as usize).min(max).max(1)
}

/// One dashboard preview row cut to the card's width in monospace cells.
/// A cut row ends in `…` so it reads as "continues", never as the row's
/// real last character.
pub(super) fn clip_preview_line(l: &str, max: usize) -> String {
    if l.chars().count() <= max {
        return l.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut s: String = l.chars().take(max - 1).collect();
    s.push('\u{2026}');
    s
}

impl App {
    pub(super) fn central(&mut self, root: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(root, |ui| {
                // Anchor for the launcher overlay (under the titlebar,
                // centered on this panel).
                self.central_rect = Some(ui.max_rect());
                if let CentralView::Dashboard(folder) = self.central_view {
                    self.dashboard(ui, folder);
                    return;
                }
                // Keep the dashboard fade reset so it scales in on next entry.
                ui.ctx().animate_bool_with_time(Id::new("dashboard-fade"), false, 0.0);
                // And re-block its Esc accelerator: the entry frame never
                // honors an Esc (see `dashboard`).
                ui.ctx().data_mut(|d| d.insert_temp(Id::new(DASH_ESC_BLOCKED), true));
                let Some(id) = self.selected else {
                    self.empty_state(ui);
                    return;
                };
                // Deleted-but-still-selected (one frame): render nothing.
                if self.state.terminal(id).is_none() {
                    return;
                }
                let central_rect = ui.max_rect();

                // Terminal card (D30): grid inside a rounded surface, inset
                // 8px all around now that the old header strip is merged into
                // the titlebar (task #21). No border stroke — the
                // TERM_BG-vs-app-background shift is the structure (seamless
                // doctrine: depth by background shift/shadow, never lines).
                let card = egui::Frame::new()
                    .fill(TERM_BG)
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(0))
                    .outer_margin(Margin {
                        left: 8,
                        right: 8,
                        top: 8,
                        bottom: 8,
                    });
                card.show(ui, |ui| {
                    self.terminal_card(ui, id);
                });

                // Blocks recall panel (P2): floats under the header's right
                // edge, above the card.
                self.blocks_panel_ui(ui.ctx(), central_rect, id);
            });
    }

    /// The character grid inside the terminal card, with debounced PTY resize.
    pub(super) fn terminal_card(&mut self, ui: &mut egui::Ui, id: Uuid) {
        // Debounced grid sizing: only resize the PTYs once the window geometry
        // has been stable for a moment. Monitor hops and drag-resizes otherwise
        // storm ConPTY with intermediate sizes, which clears the screen.
        let ppp = ui.ctx().pixels_per_point();
        let font = FontId::monospace(self.prefs.font_size);
        let (raw_w, raw_h) = ui
            .ctx()
            .fonts_mut(|f| (f.glyph_width(&font, 'm'), f.row_height(&font)));
        // Snap cell metrics to whole physical pixels for crisp columns (T2).
        let cell = egui::vec2(
            (raw_w * ppp).round().max(1.0) / ppp,
            (raw_h * ppp).round().max(1.0) / ppp,
        );
        let layout = term_view::grid_inner_size(ui.available_size());
        let target = (layout, cell);
        // Only the FOCUSED window may drive PTY resizes. Otherwise two open
        // windows of different sizes fight over each terminal's grid and thrash
        // ConPTY continuously. An unfocused window renders at whatever grid was
        // last committed; clearing any pending candidate stops it from
        // committing with stale timing when focus returns, where the normal
        // 250ms debounce re-evaluates fresh.
        let win_focused = ui.ctx().input(|i| i.focused) || self.diag_assume_focus;
        if !win_focused {
            // Only the FOCUSED window drives PTY resizes; otherwise two windows
            // of different sizes fight over each terminal's grid. Drop any
            // pending candidate so it can't commit with stale timing on refocus.
            self.pending_grid = None;
        } else if self.last_grid != Some(target) {
            let first = self.last_grid.is_none();
            let cell_changed = self.last_grid.map(|(_, c)| c).is_some_and(|pc| pc != cell);
            // A cell-metric change with a recent explicit font step is a
            // DELIBERATE click (footer stepper / Ctrl+wheel), not a
            // DPI/monitor-hop flap — it takes the live-drag regime so the
            // click lands within one throttle window instead of the 500ms
            // hysteresis (the perceived "font change takes ages" floor).
            let font_step_recent = self
                .font_step_t0
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5));
            // Two regimes:
            //  • Cell-metric change WITHOUT a font step (a ppp flap, e.g. a
            //    1080p↔4K monitor hop): each commit forces a destructive
            //    conhost repaint, so wait for 500ms of stability before
            //    committing.
            //  • Layout-only change (plain drag-resize) and explicit font
            //    steps: resize live so the grid re-wraps with no dead margins
            //    — commit on the leading edge, then at most once per 120ms,
            //    plus a trailing commit when the size settles.
            let do_commit = if first {
                true
            } else if cell_changed && !font_step_recent {
                matches!(
                    self.pending_grid,
                    Some((l, c, t0)) if l == layout && c == cell
                        && t0.elapsed() >= Duration::from_millis(500)
                )
            } else {
                self.last_resize_commit.elapsed() >= Duration::from_millis(120)
            };
            if do_commit {
                self.last_grid = Some(target);
                self.pending_grid = None;
                self.last_resize_commit = Instant::now();
                // LAZY RESIZE (font-perf fix): resize ONLY the shown terminal
                // here — its local grid and its PTY together, so the rendered
                // grid and ConPTY never diverge. Background terminals keep
                // their old geometry (a background PTY doesn't need new dims
                // until viewed) and heal through the corrective per-terminal
                // resize below the moment they are shown — the pre-existing
                // resize-on-select path (P3 §7 epoch flips ride the same
                // block). The old all-terminals loop reflowed EVERY backend's
                // scrollback on the paint thread (~0.4s frame stall at 20
                // streaming terminals, measured) and stormed 20 PTY resizes
                // → 20 conhost repaints per step, all of which the GUI then
                // parsed. Geometry stays PER-TERMINAL via layout_for (P3 §7).
                let perf_t0 = self.perf3.is_some().then(Instant::now);
                let l = self.layout_for(id, layout);
                let mut sent = false;
                if let Some(b) = self.terms.get_mut(&id) {
                    if let Some((cols, rows)) = b.resize_to(l, cell) {
                        self.send(C2D::Resize { id, cols, rows });
                        sent = true;
                    }
                }
                if let Some(t0) = perf_t0 {
                    log::info!(
                        "[perf] fontstep commit cell_changed={cell_changed} \
                         font_step={font_step_recent} sent={sent} resize_us={} \
                         wait_ms={} ms={}",
                        t0.elapsed().as_micros(),
                        self.font_perf
                            .as_ref()
                            .map(|f| f.t0.elapsed().as_millis() as u64)
                            .unwrap_or(0),
                        gui_ms()
                    );
                }
                if let Some(fp) = &mut self.font_perf {
                    let now = Instant::now();
                    fp.committed = Some(now);
                    fp.last_activity = now;
                }
            } else {
                // Remember the latest target and schedule the trailing commit.
                match self.pending_grid {
                    Some((l, c, _)) if l == layout && c == cell => {}
                    _ => self.pending_grid = Some((layout, cell, Instant::now())),
                }
                let delay = if cell_changed && !font_step_recent { 80 } else { 120 };
                ui.ctx().request_repaint_after(Duration::from_millis(delay));
            }
        }

        // Corrective per-terminal resize (P3 §7) — ALSO the lazy-resize heal
        // (font-perf fix): a hooked terminal's strip reservation can postdate
        // its attach (the epoch arrives with the Blocks sync one drain
        // later), and background terminals are deliberately left at their old
        // geometry by the commit above — they pick up the current
        // layout/cell HERE, the first frame they are shown (one reflow + one
        // PTY resize + one conhost repaint, for exactly the terminal being
        // viewed). resize_to is a no-op when nothing changed, so this fires
        // at most once per epoch flip / stale show.
        if win_focused {
            if let Some((base, cell)) = self.last_grid {
                let l = self.layout_for(id, base);
                if let Some(b) = self.terms.get_mut(&id) {
                    if let Some((cols, rows)) = b.resize_to(l, cell) {
                        self.send(C2D::Resize { id, cols, rows });
                    }
                }
            }
        }

        let hooked = self.hooked(id);
        // Dead-relaunch fix a: the strip gate widens from `hooked` to
        // `hooked || Dead || reconnecting` (composer::strip_eligible — one
        // pure predicate, same everywhere: this card split, the strip
        // itself, layout_for's geometry) so a NEVER-HOOKED dead ssh tab
        // still gets the SessionEnded `↻ Restore ⏎` affordance. The
        // hookless-eligible tab needs its composer/blocks mirrors minted
        // here (the Blocks-sync creation path only runs for hooked spawns).
        let strip_on = self.strip_eligible(id);
        if strip_on && !hooked {
            self.ensure_strip_mirrors(id);
        }
        let running =
            self.state.terminal(id).map(|t| t.status) == Some(TermStatus::Running);
        let overlay_open = self.modal.is_some()
            // The settings dialog is an egui::Modal drawn later this frame,
            // outside `modal`: without it here the grid kept keyboard focus
            // under the dialog, so the Esc that closes Settings also reached
            // the shell (and the composer's focus re-request ran under it).
            || self.settings.is_some()
            || self.search.is_some()
            || self.blocks_panel.is_some()
            || self.history.is_some()
            || self.launcher.is_some()
            // Inline rename owns the keyboard while active (§5.4/§8): the
            // composer's every-frame focus re-request and the grid both
            // stand down through this one flag.
            || self.renaming.is_some();

        // Composer signal pump for the selected terminal (P3 §2.4): gate
        // eval + settle/hold wakeup (the sanctioned self-scheduled repaints).
        // Runs for every strip-eligible terminal (fix a): a hookless dead
        // tab needs the tick so its mode derives Raw(Dead) → SessionEnded.
        let mut comp_active = false;
        let now = Instant::now();
        if strip_on {
            // Pending prompt-end upgrade (v0.1.1 quiescence capture): must
            // resolve BEFORE the tick/gate read it; an idle terminal needs
            // the scheduled wakeup (no output frame will arrive to resolve
            // on).
            if let Some(b) = self.terms.get_mut(&id) {
                if let Some(deadline) = b.poll_pending_prompt_end(now) {
                    ui.ctx()
                        .request_repaint_after(deadline.saturating_duration_since(now));
                }
            }
            let comp_had_focus = self.composers.get(&id).is_some_and(|c| c.has_focus);
            let grid_focused = win_focused && !overlay_open && !comp_had_focus;
            // typed-ssh-nested: an ATTRIBUTED inner CLI is live in this
            // terminal (the daemon opens `inner_cli` from the CLI's own exec
            // hook and clears it when its block closes). A Claude-KIND
            // terminal is a CLI session by construction — the same predicate
            // the sidebar's activity dot uses (`gui::activity_for`). While
            // one is running the permanent editor stands down so keystrokes
            // reach the CLI, not a queue.
            let cli_session = self.state.terminal(id).is_some_and(|t| {
                matches!(t.kind, crate::state::TermKind::Claude { .. })
                    || t.inner_cli.is_some()
            })
                // r2-03 wiring: the stream's own evidence of a live agent CLI
                // (`TermBackend::cli_live`: its OSC 7501 status, or the exec
                // hook's command naming one) — attribution lags a Snapshot
                // round-trip and misses aliases / unhooked nested shells. The
                // gate still needs an open block / exec span to act on it.
                || self.terms.get(&id).is_some_and(|b| b.cli_live());
            let wake = match (
                self.composers.get_mut(&id),
                self.terms.get(&id),
                self.blocks.get(&id),
            ) {
                (Some(st), Some(backend), Some(bl)) => {
                    let w = st.tick(backend, &bl.recs, running, grid_focused, cli_session, now);
                    comp_active = st.mode == ComposerMode::Compose;
                    w
                }
                _ => None,
            };
            if let Some(deadline) = wake {
                ui.ctx()
                    .request_repaint_after(deadline.saturating_duration_since(now));
            }
            // Establish composer focus BEFORE term_view reads events (Bug 1
            // focus-handoff race): request the editor's egui focus for THIS
            // frame so the grid — which may still hold focus from last frame
            // — reports !has_focus and ignores the keystroke, leaving it for
            // the editor created later this frame. Without it, a key in the
            // arm frame lands in the grid (raw → episode used → the arm is
            // dismissed): the confirmed "typing goes raw at a fresh prompt"
            // cause. Held every frame while armed (want_focus set on the
            // transition, then has_focus) so no key can slip through; the
            // §13.1 alt-tab non-seize is preserved because want_focus is only
            // set when the grid held focus and is cleared once confirmed.
            if comp_active && win_focused && !overlay_open {
                let hold = self
                    .composers
                    .get(&id)
                    .is_some_and(|c| c.want_focus || c.has_focus);
                let ed_id = Id::new(("composer", id));
                // Skip the re-request once the editor already holds focus:
                // request_focus interrupts IME every frame otherwise (see the
                // grid guard in term_view). On the arm frame has_focus is still
                // false (the grid held it last frame) so this fires exactly as
                // before, handing focus to the editor created later this frame.
                if hold && !ui.ctx().memory(|m| m.has_focus(ed_id)) {
                    ui.ctx().memory_mut(|m| m.request_focus(ed_id));
                }
            }
            // Shift+PageUp/PageDown page the scrollback while the composer
            // holds the keyboard too — the grid's own convention (term_view),
            // which only a focused grid saw, so you could not scroll back
            // while typing. The editor has no use for them; full-screen
            // apps (alt screen) keep theirs.
            if comp_active && comp_had_focus && win_focused && !overlay_open {
                if let Some(b) = self.terms.get_mut(&id) {
                    if !b.mode().contains(TermMode::ALT_SCREEN) {
                        let pages = ui.input_mut(|i| {
                            let mut pages = 0i32;
                            i.events.retain(|e| match e {
                                egui::Event::Key { key, pressed, modifiers, .. }
                                    if modifiers.shift_only()
                                        && matches!(key, egui::Key::PageUp | egui::Key::PageDown) =>
                                {
                                    if *pressed {
                                        pages += if *key == egui::Key::PageUp { 1 } else { -1 };
                                    }
                                    false
                                }
                                _ => true,
                            });
                            pages
                        });
                        if pages != 0 {
                            let rows = b.size.rows as i32;
                            b.scroll(pages * rows, &mut Vec::new());
                        }
                    }
                }
            }
            // A released SubmitHold whose command is grid-verified becomes a
            // PERMANENT history cover (the flicker fix): the submitted row
            // keeps `❯ cmd` styling instead of ever reverting to raw `PS …>`.
            // The backend owns the covers, so drain the composer's outbox here
            // (mutable-backend context) right after tick.
            if let Some((line, col, cwd, cmd)) = self
                .composers
                .get_mut(&id)
                .and_then(|c| c.take_pending_history_cover())
            {
                if let Some(b) = self.terms.get_mut(&id) {
                    b.add_history_cover(line, col, cwd, cmd);
                }
            }
            // Raced-arm reclaim (P4): send the clear chord that empties the
            // shell line whose type-ahead the composer just pulled into the
            // draft. Sanctioned send path; the reclaimed text is now the
            // draft, so the shell line must be cancelled to avoid a double.
            if let Some(bytes) = self
                .composers
                .get_mut(&id)
                .and_then(|c| c.take_pending_clear())
            {
                self.send(C2D::Input { id, bytes });
            }
        }

        // Don't let the grid grab keyboard focus while the search field,
        // the blocks panel, the history popup, or the launcher is open
        // (typing must land in their filters), or while the composer owns
        // the prompt episode (P3 §3 extended by P4 §3.6 and selector D14:
        // modal > launcher > search > blocks panel = history popup >
        // composer > grid).
        let no_surface = self.modal.is_none()
            && self.settings.is_none()
            && self.search.is_none()
            && self.blocks_panel.is_none()
            && self.history.is_none()
            && self.launcher.is_none()
            && self.renaming.is_none();
        self.glyphs.sync(font.clone(), ppp);
        // Borrow order: evaluate the Re-run gate first (immutable, ends),
        // then hold `search`, `blocks` and `terms` together — disjoint fields.
        let can_rerun = self.can_rerun(id);
        // F5c: rows rotating into history invalidate the stored match Points.
        // Recompute on drift (debounced 250ms — the all-matches pass walks
        // the whole scrollback); until then the current-match highlight is
        // withheld below rather than painted on arbitrary rows.
        let cur_hist = self.terms.get(&id).map(|b| b.history_size()).unwrap_or(0);
        if self.search.as_ref().is_some_and(|s| {
            // Adaptive drift debounce: while the user is driving the search
            // (query edit / step within ~2s) the 250ms cadence keeps the
            // counter fresh; PURE output drift rebuilds at 1s — the F5c
            // staleness gate below withholds the current-match highlight
            // either way until the rebuild lands, so nothing stale paints.
            let debounce = if s.last_user.elapsed() < Duration::from_secs(2) {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(1)
            };
            !s.query.is_empty()
                && s.matches_history != cur_hist
                && s.last_build.elapsed() >= debounce
        }) {
            self.recompute_search(id);
        }
        // C2: one predicate evaluation for this frame's paint decisions —
        // the same `collapsed_lane` question `layout_for` answered for the
        // commit/heal resizes above (single source; computed here, before
        // the long-lived search borrow below).
        let collapsed_lane = strip_on.then(|| self.collapsed_lane(id)).flatten();
        let strip_collapsed = collapsed_lane.is_some();
        // cli-strip-parity: the band collapsed because an attributed inner
        // CLI owns the keyboard. The strip is gone (parity with a native CLI
        // terminal) but the ⌨ escape hatch is NOT — it is the only route back
        // to the editor while the CLI runs, so it keeps its pre-input
        // hit-test over the collapsed band and `composer::show` keeps a real
        // widget on that one 22px corner (which is also what stops the same
        // click reaching the CLI as a mouse report).
        let cli_collapsed = collapsed_lane == Some(composer::LaneContent::CliSession);
        // The drop family, resolved before the search borrow below locks
        // `self` for method calls (only while an OS drag hovers).
        let hover_fam = ui
            .ctx()
            .input(|i| !i.raw.hovered_files.is_empty())
            .then(|| self.drop_family_of(id));
        let (sre, curm) = match &mut self.search {
            Some(s) => (
                s.regex.as_mut(),
                (s.matches_history == cur_hist)
                    .then(|| s.matches.get(s.current).cloned())
                    .flatten(),
            ),
            None => (None, None),
        };
        let mut write = Vec::new();
        let mut block_action = None;
        let mut grid_clicked = false;
        let mut grid_click_pos = None;
        let mut cover_rect = None;
        let mut grid_resp: Option<egui::Response> = None;
        let mut rclick_forwarded = false;
        let mut chrome_click = false;
        let mut middle_paste = false;
        let mut paste_pending: Option<String> = None;
        // Composer prompt-row cover intent (P3, seamless redesign): when the
        // armed composer provably owns a clean at-rest prompt, the grid
        // paints its background over the shell's prompt row and the composer
        // renders THE one prompt there. Certainty gates: armed + live latch
        // + cursor exactly at the captured prompt end; term_view adds the
        // at-rest viewport + on-screen row checks. Any failure ⇒ no cover,
        // raw rendering. A live SubmitHold pins the cover to its recorded row
        // through the handoff (Bug 3) regardless of mode and cursor — the
        // single-source gate lives in composer::cover_line_for (unit-tested).
        let mut cover_line = match (self.composers.get(&id), self.terms.get(&id)) {
            (Some(st), Some(b)) => composer::cover_line_for(st, b, comp_active, now),
            _ => None,
        };
        // QOL §4.7: drop-target hover wash + label (runs only while an OS
        // drag hovers the window). Field-level reads only — the (sre, curm)
        // search borrow is still live here. (The v1 ssh-refusal linger died
        // with #26: ssh drops now upload, and the consent dialog / progress
        // toast is the landing feedback.)
        let presented_now = self
            .state
            .terminal(id)
            .map(|t| presented_status(t.status, t.asleep))
            .unwrap_or(PresentedStatus::Dead);
        let drop_label = {
            let (hover_files, hover_n) = ui.ctx().input(|i| {
                (
                    i.raw
                        .hovered_files
                        .iter()
                        .filter_map(|f| f.path.clone())
                        .collect::<Vec<PathBuf>>(),
                    i.raw.hovered_files.len(),
                )
            });
            if hover_n > 0 {
                let fam = hover_fam.unwrap_or(drop::DropFamily::Other);
                Some(drop::hover_label(
                    &fam,
                    comp_active,
                    presented_now == PresentedStatus::Running,
                    &hover_files,
                    hover_n,
                ))
            } else {
                None
            }
        };
        let view_opts = term_view::ViewOpts {
            copy_on_select: self.prefs.copy_on_select,
            paste_warn: self.prefs.paste_warn,
            drop_label,
            asleep: asleep_wash(presented_now),
        };
        // Card split (P3 §7): hooked terminals draw the grid above a 36px
        // composer strip; hookless terminals keep today's single call
        // byte-for-byte. C2: under a STABLE full-screen app the strip
        // collapses and the grid takes the whole card — `strip_collapsed`
        // is the same `collapsed_lane` predicate `layout_for` consulted for
        // the PTY size this frame (single source: paint and grid dims can
        // never disagree; the ±rows resize rode the debounced commit /
        // corrective-heal machinery above).
        let full = ui.available_rect_before_wrap();
        let grid_area = if strip_on && !strip_collapsed {
            Rect::from_min_max(
                full.min,
                Pos2::new(full.max.x, full.max.y - composer::STRIP_H),
            )
        } else {
            full
        };
        // ── THE ESCAPE HATCH, RESOLVED BEFORE INPUT DISPATCH ────────────
        // The strip is painted AFTER the grid, so a ⌨ click handled in
        // `composer::show` cannot rescue the keys this same frame already
        // handed to the loser of the handoff. Hit-test the (fixed, shared)
        // ⌨ slot here instead — before term_view's input pump — and apply
        // the ownership change now; `show` sees `kbd_click_resolved` and
        // does not toggle a second time on the same click.
        //
        // The press ORIGIN must be inside the slot too: a drag-select that
        // began on the grid and released over the strip is not a click on
        // this control.
        if strip_on {
            // The flag is one-frame and must be cleared even when the band
            // is collapsed (no pre-resolution happens there — the pixels
            // belong to the grid), or a stale `true` would swallow the next
            // real click inside `show`.
            if let Some(st) = self.composers.get_mut(&id) {
                st.kbd_click_resolved = false;
            }
        }
        // An open modal / popup / rename owns the keyboard (selector D14):
        // the strip's toggle stands down under it, exactly like the editor's
        // focus grab above.
        // An open context menu owns the click too: a menu item that happens
        // to overlap the ⌨ corner must not also flip keyboard ownership
        // underneath (the raw pointer test below sees no layers).
        if strip_on
            && (!strip_collapsed || cli_collapsed)
            && !overlay_open
            && !egui::Popup::is_any_open(ui.ctx())
        {
            let kbd = composer::kbd_rect_for(Rect::from_min_max(
                Pos2::new(full.min.x, full.max.y - composer::STRIP_H),
                full.max,
            ));
            let hit = ui.ctx().input(|i| {
                i.pointer.primary_released()
                    && i.pointer.press_origin().is_some_and(|p| kbd.contains(p))
                    && i.pointer
                        .latest_pos()
                        .or_else(|| i.pointer.interact_pos())
                        .is_some_and(|p| kbd.contains(p))
            });
            let toggled = match (self.composers.get_mut(&id), self.terms.get(&id)) {
                (Some(st), Some(b)) if hit && composer::kbd_toggle_available(st, b, running) => {
                    st.toggle_keyboard_owner();
                    true
                }
                _ => false,
            };
            if let Some(st) = self.composers.get_mut(&id) {
                st.kbd_click_resolved = toggled;
            }
            if toggled {
                // The editor may have just been promoted past a Blocked
                // gate: recompute this frame's routing so the grid stands
                // down and the editor's focus request below is honored.
                comp_active =
                    self.composers.get(&id).map(|c| c.mode) == Some(ComposerMode::Compose);
                // r2-01 (integrated, Neon #18): the prompt-row cover follows
                // the new owner THIS frame — handing the keyboard to the
                // terminal used to keep the shell's prompt row blanked for a
                // frame (and a take-back left it uncovered for one).
                cover_line = match (self.composers.get(&id), self.terms.get(&id)) {
                    (Some(st), Some(b)) => composer::cover_line_for(st, b, comp_active, now),
                    _ => None,
                };
                if comp_active {
                    let ed_id = Id::new(("composer", id));
                    ui.ctx().memory_mut(|m| m.request_focus(ed_id));
                } else {
                    ui.ctx().memory_mut(|m| m.surrender_focus(Id::new(("composer", id))));
                }
            }
        }
        // Re-derive after the pre-input handoff above (it can move ownership
        // in EITHER direction, and this frame's grid pump must see the
        // result, not last frame's).
        let focused = no_surface && !comp_active;
        // Dead-relaunch gate, decided at the PRESS (the release frame is too
        // late: an overlay closed by this very press is already gone, and the
        // grid has already dropped the selection the click was clearing).
        // A press that dismisses an overlay / a menu or clears a selection is
        // that gesture, not a request to relaunch.
        let press_key = Id::new(("dead-click-clean", id));
        if ui.input(|i| i.pointer.primary_pressed()) {
            let had_sel = self.terms.get(&id).is_some_and(|b| b.selection_text().is_some());
            let clean = !overlay_open && !had_sel && !egui::Popup::is_any_open(ui.ctx());
            ui.ctx().data_mut(|d| d.insert_temp(press_key, clean));
        }
        {
            let bctx = self.blocks.get(&id).and_then(|b| {
                (!b.recs.is_empty()).then_some(term_view::BlockViewCtx {
                    recs: &b.recs,
                    can_rerun,
                })
            });
            if let Some(backend) = self.terms.get_mut(&id) {
                let (resp, out) = if strip_on {
                    let mut child = ui.new_child(
                        UiBuilder::new().max_rect(grid_area).layout(*ui.layout()),
                    );
                    term_view::show(
                        &mut child,
                        backend,
                        &self.bindings,
                        font.clone(),
                        focused,
                        &mut self.url_regex,
                        &mut self.glyphs,
                        &mut self.render_scratch,
                        ppp,
                        sre,
                        curm,
                        bctx,
                        cover_line,
                        view_opts,
                    )
                } else {
                    term_view::show(
                        ui,
                        backend,
                        &self.bindings,
                        font.clone(),
                        focused,
                        &mut self.url_regex,
                        &mut self.glyphs,
                        &mut self.render_scratch,
                        ppp,
                        sre,
                        curm,
                        bctx,
                        None,
                        view_opts,
                    )
                };
                grid_clicked = resp.clicked();
                grid_click_pos = resp.interact_pointer_pos();
                grid_resp = Some(resp);
                cover_rect = out.cover;
                rclick_forwarded = out.rclick_forwarded;
                middle_paste = out.middle_paste;
                paste_pending = out.paste_pending;
                // Copy synthesis must match paint (§6): record the row the
                // current-prompt cover keeps out of view this frame so
                // selection_text can substitute "" for it. r2-10: that is
                // `blanked_line` — at a settled prompt the bottom pin retires
                // the blanked row just below the edge, so `out.cover` is None
                // there and Select All + Copy leaked the raw prompt row.
                backend.cur_blank_line = out.blanked_line;
                // r2-10: a click consumed by the view's chrome (toolbar
                // buttons incl. Copy command, the jump pill, the scrollbar, a
                // Ctrl+click link) — true on its press and release frames.
                chrome_click = out.chrome_click;
                write = out.write;
                block_action = out.block;
            }
        }
        // r2-09/r2-10: a press the view's chrome consumed is not a clean
        // body press (the dead-relaunch gate is decided at the press, before
        // the view ran this frame).
        if chrome_click && ui.input(|i| i.pointer.primary_pressed()) {
            ui.ctx().data_mut(|d| d.insert_temp(press_key, false));
        }
        if !write.is_empty() {
            // D7: ANY raw bytes headed for this PTY (keys, grid paste,
            // wheel-to-arrows, mouse reports) use the prompt episode and
            // dismiss an armed composer — before the send, so this frame's
            // routing is already truthful.
            if let Some(st) = self.composers.get_mut(&id) {
                st.on_raw_input(Instant::now());
            }
            // v0.1.1: freeze a pending prompt-end upgrade — the echo of
            // these bytes must never be folded into the captured prompt.
            if let Some(b) = self.terms.get_mut(&id) {
                b.note_input();
            }
            self.rearm_attention(id); // Bug A: user input re-arms amber
            // P6b §5.2 observed-raw capture (the deliberate-yield path — with
            // post-submit typeahead, composed keys never reach here): a raw
            // Enter at a hooked cmd prompt is the only executions witness cmd
            // has (no exec hook; echo bytes are editing-key soup). Read the
            // FINAL rendered input row (reclaim_text — exact regardless of
            // editing keys) and record it write:false BEFORE the Enter ships,
            // so the synthetic block opens at the pre-echo journal head.
            // Best-effort by design: multi-line/mid-line/stale reclaims and
            // pre-P6b daemons skip the record, never the keystrokes.
            if self.family_is_cmd(id) && self.ipc.as_ref().is_some_and(|c| c.proto >= 6) {
                let observed = self.terms.get(&id).and_then(|b| {
                    let latched = b
                        .block_feed
                        .as_ref()
                        .is_some_and(|f| f.prompt_end.is_some());
                    if !latched || !composer::bytes_contain_enter(&write, b.win32_input) {
                        return None;
                    }
                    match b.reclaim_text() {
                        term_backend::Reclaim::Text(t) if !t.trim().is_empty() => {
                            Some(t.trim().to_string())
                        }
                        _ => None,
                    }
                });
                if let Some(cmdline) = observed {
                    self.send(C2D::SubmitCommand {
                        id,
                        cmd: cmdline,
                        write: false,
                    });
                }
            }
            // Chunked: `write` carries grid pastes (Ctrl+V on the raw grid),
            // which can be arbitrarily large.
            self.send_input(id, write);
        }
        if grid_clicked {
            // Dead-relaunch fix a: a PLAIN primary click anywhere on a dead
            // terminal's body relaunches it — the same RestartTerminal the
            // strip's ↻ Restore sends. Plainly-dead only: asleep keeps its
            // explicit Wake, reconnecting keeps its supervision (their
            // click ownership is untouched), and a modifier click stays
            // with its own gesture (Ctrl+click = link open; drag-select
            // never reports clicked()). Never fires on a running terminal.
            let dead_plain = self.state.terminal(id).is_some_and(|t| {
                t.status == TermStatus::Dead && !t.asleep && !t.reconnecting
            });
            let plain_mods = ui.ctx().input(|i| i.modifiers.is_none());
            let press_clean = ui.ctx().data(|d| d.get_temp::<bool>(press_key)).unwrap_or(false);
            if relaunch_on_click(dead_plain, plain_mods, press_clean, block_action.is_some() || chrome_click) {
                self.send(C2D::RestartTerminal { id });
            }
            // A click on the covered prompt row is a click on OUR prompt —
            // focus the editor. Any OTHER pointer interaction with the grid
            // (click, drag-select, wheel) leaves the composer exactly as it
            // was: pointer events never disarm (Bug 4 — selecting scrollback
            // used to blur to Raw(UserRaw) and consume the episode). A
            // pointer produces no PTY bytes at an idle prompt (MOUSE_MODE is
            // gate-blocked while armed), so yield-to-raw remains exclusively
            // the ⌨ toggle, Esc, and actual raw bytes headed for the PTY.
            let on_cover = cover_rect
                .zip(grid_click_pos)
                .is_some_and(|(r, p)| r.contains(p));
            if on_cover {
                if let Some(st) = self.composers.get_mut(&id) {
                    st.want_focus = true;
                }
            } else if plain_mods && block_action.is_none() && !chrome_click {
                // r2-02 busy-scoped click-to-yield: WHILE A COMMAND RUNS (no
                // latch, no cover, no armed episode), a plain click on the
                // live rows (the cursor's row and below) hands the keyboard
                // to the program. It is the mouse-first way to answer a
                // question the detector missed. A click into scrollback
                // keeps typing in the editor, and `busy_click_yield` is a
                // strict no-op at a prompt (Bug 4 above).
                if let (Some(st), Some(b), Some(card), Some(pos)) = (
                    self.composers.get_mut(&id),
                    self.terms.get(&id),
                    grid_resp.as_ref().map(|r| r.rect),
                    grid_click_pos,
                ) {
                    let recs = self
                        .blocks
                        .get(&id)
                        .map(|bl| bl.recs.as_slice())
                        .unwrap_or(&[]);
                    // The scrollbar lives in the right padding: a click on
                    // its track is scrolling, not answering.
                    let on_scrollbar = pos.x > card.max.x - super::term_view::PAD_R - 4.0;
                    let live =
                        !on_scrollbar && super::prompt_detect::live_rows_contain(b, card, pos.y);
                    st.busy_click_yield(b, recs, live, now);
                }
            }
        }
        // QOL §6.1: middle-click release pastes the clipboard through the
        // mode router — Compose ⇒ draft, raw ⇒ the §5 gate then the PTY
        // (one gate, no bypass surface).
        if middle_paste {
            if let Some(text) = clipboard_text() {
                self.route_paste(ui.ctx(), id, &text);
            }
        }
        // QOL §5: a raw grid paste tripped the safety gate — nothing was
        // written; confirm first (re-encoded at confirm time).
        if let Some(text) = paste_pending {
            self.modal = Some(Modal::ConfirmPaste {
                id,
                text,
                dont_warn: false,
            });
        }

        // ── QOL §3: the terminal-area context menu, attached to the grid
        // response. A right-click forwarded to a MOUSE_MODE app never opens
        // it (R3 — gating the CALL means egui never sees that click);
        // Shift+right-click always menus. Menu widgets live in an egui menu
        // layer, so their clicks never reach the grid's raw-event input path
        // (blocks-panel precedent), and opening/clicking is pointer-only —
        // invariant 3: the composer episode is never consumed here. The menu
        // is content-scoped: lifecycle verbs stay on the sidebar row.
        if let Some(resp) = &grid_resp {
            if !rclick_forwarded {
                resp.context_menu(|ui| {
                    menu_item_style(ui);
                    ui.set_min_width(200.0);
                    let presented = self.presented(id);
                    let has_sel = self
                        .terms
                        .get(&id)
                        .is_some_and(|b| b.selection_text().is_some());
                    let last_closed = self.blocks.get(&id).and_then(|b| {
                        b.recs
                            .iter()
                            .rev()
                            .find(|r| r.end_off.is_some())
                            .map(|r| (r.start_off, r.cmd.clone()))
                    });
                    let gates = menu_gates(
                        presented,
                        self.can_rerun(id),
                        last_closed.is_some(),
                        self.resolve_local_cwd(id).is_some(),
                        self.terms.get(&id).map(|b| b.history_size()).unwrap_or(0),
                    );
                    // Copy — the §6 synthesized copy (menu Copy must match
                    // paint exactly like Ctrl+C does; DO-NOT 4).
                    if ui.add_enabled(has_sel, egui::Button::new("Copy")).clicked() {
                        if let Some(text) =
                            self.terms.get(&id).and_then(|b| b.selection_text())
                        {
                            ui.ctx().copy_text(text);
                        }
                        ui.close();
                    }
                    if ui.add_enabled(gates.paste, egui::Button::new("Paste")).clicked() {
                        if let Some(text) = clipboard_text() {
                            self.route_paste(ui.ctx(), id, &text);
                        }
                        ui.close();
                    }
                    // Copy stays a second, deliberate click (WT parity —
                    // DO-NOT 2: never auto-copy the Select all).
                    if ui.button("Select all").clicked() {
                        if let Some(b) = self.terms.get_mut(&id) {
                            b.select_all();
                        }
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Find").clicked() {
                        self.open_search();
                        ui.close();
                    }
                    if ui
                        .add_enabled(gates.open_cwd, egui::Button::new("Open cwd in Explorer"))
                        .clicked()
                    {
                        if let Some(dir) = self.resolve_local_cwd(id) {
                            // C6: a stale/removed dir clicks into nothing —
                            // say so instead.
                            let fail = if !dir.exists() {
                                Some(format!("Folder no longer exists: {}", dir.display()))
                            } else {
                                open::that_detached(&dir)
                                    .err()
                                    .map(|e| format!("Could not open {}: {e}", dir.display()))
                            };
                            if let Some(title) = fail {
                                self.toasts.push(toast::Toast {
                                    kind: toast::ToastKind::Error,
                                    title,
                                    detail: Vec::new(),
                                    ttl: Some(Duration::from_secs(6)),
                                    action: None,
                                });
                            }
                        }
                        ui.close();
                    }
                    let rerun_label = match &last_closed {
                        Some((_, cmd)) => {
                            // One line: a multi-line command's `\n` made a
                            // tall menu row that read as several items.
                            format!("Rerun last: {}", middle_ellipsize(&one_line(cmd), 32))
                        }
                        None => "Rerun last".to_string(),
                    };
                    // Extend, never wrap: a wrapped menu row reads as two
                    // items (the ellipsize already bounds the width).
                    if ui
                        .add_enabled(
                            gates.rerun,
                            egui::Button::new(rerun_label)
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .clicked()
                    {
                        if let Some((off, _)) = last_closed {
                            self.rerun_block(id, off);
                        }
                        ui.close();
                    }
                    ui.separator();
                    if ui
                        .add_enabled(gates.clear, egui::Button::new("Clear scrollback"))
                        .clicked()
                    {
                        self.clear_scrollback(id);
                        ui.close();
                    }
                    // §6.2: the one visible entry point a settings-UI-free
                    // app has for the copy-on-select pref.
                    let mut cos = self.prefs.copy_on_select;
                    if ui.checkbox(&mut cos, "Copy on select").changed() {
                        self.prefs.copy_on_select = cos;
                        self.save_prefs();
                    }
                });
            }
        }

        // Composer strip (P3 §6.3). Runs for every strip-eligible terminal
        // — hooked in EVERY state (alt-screen, Dead, busy), plus hookless
        // Dead/reconnecting tabs (fix a: the relaunch affordance). C2: while
        // collapsed the band's rect overlaps the grid's bottom rows —
        // composer::show then paints at most the hover-peek overlay there
        // and registers no interaction (the pixels belong to the grid);
        // every other state keeps the real reserved band. cli-strip-parity
        // carve-out: a band collapsed for CLI OWNERSHIP keeps ONE live
        // widget, the ⌨ corner (the only route back to the editor while the
        // CLI runs), scoped to 22px so the rest of the band still belongs to
        // the grid.
        if strip_on {
            let strip_rect = Rect::from_min_max(
                Pos2::new(full.min.x, full.max.y - composer::STRIP_H),
                full.max,
            );
            // Lane cwd: feed-time hook cwd first (updates the frame the
            // fresh prompt renders — the stale-`cd` lane bug), Snapshot meta
            // as the fallback (cmd's static PROMPT carries no cwd payload;
            // its meta rides the daemon's prompt-time broadcast instead).
            let prompt_cwd = self
                .terms
                .get(&id)
                .and_then(|b| b.feed_cwd().map(str::to_owned))
                .or_else(|| {
                    // v0.1.1: the shared display rule — a WSL/ssh lane chip
                    // must never fall back to a `C:\` string.
                    self.state.terminal(id).map(|t| t.display_cwd())
                });
            // remote-completion: the listing cache must EXIST before the
            // FIRST Tab, or that Tab reads as "nothing to ask" and no ask can
            // ever create it — the v0.1.20 field bug. `comp_cache_for` hands
            // every terminal one whenever the daemon can answer.
            let comp_supported = self.completion_supported();
            let mut comp_write = Vec::new();
            let mut comp_request: Option<String> = None;
            let mut spacer_gesture = false;
            let mut toggle_history = false;
            let mut wake_clicked = false;
            let mut restore_clicked = false;
            let mut cancel_reconnect_clicked = false;
            let mut retry_reconnect_clicked = false;
            self.history_btn_rect = None;
            // r2-04: the shell worlds the composer's Up arrow is scoped by.
            if let Some(st) = self.composers.get_mut(&id) {
                st.shell_hist = self.shell_hist.get(&id).cloned();
                // r2-09 (integrated): the nested chain crossed to another
                // machine (a typed ssh) — Tab's remote witness for WSL tabs.
                st.nested_remote = nested_chain_is_remote(self.state.terminal(id).and_then(|t| t.nested_chain.as_ref()));
            }
            // remote-completion: disjoint field borrows — the cache is read
            // beside the composer it serves, never through it.
            if let (Some(st), Some(backend), Some(bl), remote) = (
                self.composers.get_mut(&id),
                self.terms.get(&id),
                self.blocks.get(&id),
                comp_cache_for(&mut self.comp_cache, id, comp_supported),
            ) {
                let out = composer::show(
                    ui,
                    strip_rect,
                    grid_area,
                    id,
                    st,
                    backend,
                    &bl.recs,
                    bl.epoch,
                    running,
                    strip_collapsed,
                    overlay_open,
                    font,
                    cover_line,
                    prompt_cwd.as_deref(),
                    remote.map(|c| c as &dyn composer::RemoteDirs),
                );
                st.has_focus = out.has_focus;
                comp_write = out.write;
                spacer_gesture = out.spacer_gesture;
                toggle_history = out.toggle_history;
                wake_clicked = out.wake;
                restore_clicked = out.restore;
                cancel_reconnect_clicked = out.cancel_reconnect;
                retry_reconnect_clicked = out.retry_reconnect;
                self.history_btn_rect = out.history_btn;
                comp_request = out.comp_request;
            }
            // remote-completion: ship the ask the completer parked, deduped
            // by this client's own in-flight map so a double Tab is one
            // request. Proto-gated: an older daemon drops the connection on
            // an undecodable C2D variant (the color-tag/sleep skew pattern).
            //
            // Observability (v0.1.21): a Tab that asks and a Tab that cannot
            // ask are both logged at `info!`, because v0.1.20 recorded
            // NEITHER and the field report was unanswerable from the logs.
            // `should_ask` throttles this hard (one line per directory per
            // COMP_INFLIGHT), so a held Tab cannot flood gui.log.
            if let Some(dir) = comp_request {
                if self.completion_supported() {
                    let c = self.comp_cache.entry(id).or_default();
                    if c.should_ask(&dir) {
                        c.pending.insert(dir.clone(), std::time::Instant::now());
                        log::info!("terminal {id}: remote completion asking for {dir}");
                        self.send(C2D::RequestCompletion { id, dir });
                    }
                } else {
                    log::info!(
                        "terminal {id}: remote completion of {dir} not asked — this daemon is \
                         older than proto 14; Tab stays a no-op in remote worlds until it restarts"
                    );
                }
            }
            if wake_clicked || restore_clicked {
                // SLEEP: the strip's Wake ▸ — RestartTerminal IS wake (S5).
                // Dead lane's Restore ▸ is the same verb (restore = launch).
                self.send(C2D::RestartTerminal { id });
            }
            if cancel_reconnect_clicked && self.reconnect_supported() {
                self.send(C2D::CancelReconnect { id });
            }
            if retry_reconnect_clicked && self.manual_retry_supported() {
                // Fix b: user-initiated bounded reconnect (proto 13).
                self.send(C2D::RetryReconnect { id });
            }
            if toggle_history {
                if self.history.is_some() {
                    self.history = None;
                } else {
                    // One floating surface at a time (P4 §3.5 + selector §1.3).
                    self.search = None;
                    self.blocks_panel = None;
                    self.launcher = None;
                    self.history = Some(HistoryPopup::new());
                    // LOW-9: move egui focus to the popup's query field the
                    // instant it opens (the composer's arm-frame fix, same
                    // mechanism) — otherwise the grid/composer editor keeps
                    // focus until the popup's own request_focus runs at the
                    // END of this frame, and a fast keystroke leaks to the
                    // PTY or into the draft.
                    ui.ctx().memory_mut(|m| {
                        m.request_focus(Id::new(("history_query", id)))
                    });
                }
            }
            // The popup anchors above the strip; drawn after the strip so it
            // floats over the grid (Foreground order handles z).
            self.history_popup_ui(ui.ctx(), strip_rect, id, prompt_cwd.as_deref());
            if !comp_write.is_empty() {
                // Same post-send behavior as write_and_pin: submissions jump
                // the viewport back to the live bottom.
                if let Some(b) = self.terms.get_mut(&id) {
                    b.scroll_to_bottom();
                    // v0.1.1: composer-authored bytes (submission / chord)
                    // freeze a pending prompt-end upgrade like any input.
                    b.note_input();
                    // Empty-Enter "more lines" gesture: mark the row the
                    // composer just left a blank spacer cover the same frame
                    // the armed cover drops, so no raw `PS …>` flashes on it
                    // during the re-prompt round-trip.
                    if spacer_gesture {
                        b.mark_prompt_spacer();
                    }
                }
                self.rearm_attention(id); // Bug A: user input re-arms amber
                // Chunked: a composer submission can carry a large paste.
                self.send_input(id, comp_write);
            }
            // P6b §5.2: a Cmd-family submission produced no bytes — it rides
            // the SubmitCommand ledger verb instead (the daemon writes AND
            // records). Exactly one of comp_write / the outbox is populated
            // per dispatch; SubmitHold/cover mechanics already ran in show().
            if let Some(cmdline) = self
                .composers
                .get_mut(&id)
                .and_then(|c| c.take_submit_cmd())
            {
                self.send_cmd_submission(id, cmdline);
            }
            ui.advance_cursor_after_rect(full);
        }
        match block_action {
            Some(term_view::BlockAction::CopyOutput(off)) => self.copy_block_output(id, off),
            Some(term_view::BlockAction::Rerun(off)) => self.rerun_block(id, off),
            None => {}
        }
    }

    /// Empty central panel. First run / zero terminals: the LAUNCHER CONTENT
    /// embeds inline (§6.1/D11) — no modal, no dead text; the selector is the
    /// first thing a new user sees. Terminals-exist-but-none-selected (rare
    /// transient): the old icon + text, button opens the launcher.
    pub(super) fn empty_state(&mut self, ui: &mut egui::Ui) {
        // Cold start (polish-10's latch): until the daemon's first snapshot
        // lands, an empty state is "not known yet" — paint nothing rather
        // than flash "Start a terminal" (and run the embedded launcher's
        // session scan) for the moment before the terminals arrive. A daemon
        // that never answers says so in its floating banner pill.
        if !self.first_snapshot_applied {
            return;
        }
        if self.state.terminals.is_empty() {
            if !self.launcher.as_ref().is_some_and(|l| l.embedded) {
                self.launcher = Some(self.fresh_launcher(None, true));
            }
            self.launcher_drift_rebuild();
            let avail = ui.available_size();
            let w = 560.0f32.min(avail.x - 32.0).max(200.0);
            ui.add_space(avail.y * 0.24);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Start a terminal")
                        .font(semibold(15.0))
                        .color(TEXT),
                );
            });
            ui.add_space(12.0);
            let full = ui.available_rect_before_wrap();
            let body = Rect::from_min_max(
                Pos2::new(full.center().x - w / 2.0, full.min.y),
                Pos2::new(full.center().x + w / 2.0, full.max.y - 12.0),
            );
            let mut st = self.launcher.take().expect("just ensured");
            // The embedded launcher's keys stand down under any dialog —
            // the settings dialog included (it is not a `modal`).
            let keys_enabled = self.modal.is_none() && self.settings.is_none();
            let out = {
                let vc = launcher::ViewCtx {
                    folders: &self.state.folders,
                    keys_enabled,
                    embedded: true,
                    width: w,
                    // Never negative on a short window (banners up, min
                    // height): the list keeps a usable few rows.
                    max_h: (body.height() - 74.0).max(80.0),
                };
                let mut child = ui.new_child(
                    UiBuilder::new()
                        .max_rect(body)
                        .layout(egui::Layout::top_down(Align::Min)),
                );
                launcher::view(&mut child, &mut st, &vc)
            };
            self.launcher = Some(st);
            self.handle_launcher_out(out);
            return;
        }
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.32);
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
            draw_icon(ui.painter(), rect, Icon::Terminal, TEXT_FAINT);
            ui.add_space(14.0);
            ui.label(
                RichText::new("No terminal selected")
                    .font(semibold(15.0))
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new("Create a terminal, or pick one from the sidebar.")
                    .size(13.0)
                    .color(TEXT_MUTED),
            );
            ui.add_space(16.0);
            if primary_button(ui, "New terminal", false, true).clicked() {
                self.open_launcher(ui.ctx(), None);
            }
        });
    }

    /// Card dashboard (V-C): a responsive grid of live terminal previews,
    /// folder-scoped or all. Clicking a card selects that terminal.
    pub(super) fn dashboard(&mut self, ui: &mut egui::Ui, folder: Option<Uuid>) {
        // Scale-in / fade-in for the whole surface (V6).
        let anim = ui
            .ctx()
            .animate_bool_with_time_and_easing(
                Id::new("dashboard-fade"),
                true,
                0.14,
                egui::emath::easing::cubic_out,
            );
        ui.multiply_opacity(anim);
        if anim < 1.0 {
            ui.ctx().request_repaint();
        }

        // Esc = ← Back (a silent accelerator for the visible button). Only
        // when nothing else could own that Esc, this frame AND last frame:
        // several Esc handlers read `key_pressed` without consuming it, so
        // an Esc that just closed a launcher / rename / popup must not also
        // leave the dashboard.
        let esc_blocked_now = self.modal.is_some()
            || self.launcher.is_some()
            || self.renaming.is_some()
            || self.search.is_some()
            || self.history.is_some()
            || self.blocks_panel.is_some()
            || self.settings.is_some()
            || self.drag.is_some()
            || egui::Popup::is_any_open(ui.ctx())
            || ui.ctx().memory(|m| m.focused().is_some());
        let esc_key = Id::new(DASH_ESC_BLOCKED);
        let esc_blocked_prev = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(esc_key))
            .unwrap_or(true);
        ui.ctx().data_mut(|d| d.insert_temp(esc_key, esc_blocked_now));
        if !esc_blocked_now
            && !esc_blocked_prev
            && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            // Like ← Back: this frame still paints the dashboard (no blank
            // frame), the next one the terminal.
            self.leave_dashboard();
        }

        // A folder deleted while its dashboard is up: fall back to the
        // all-terminals view instead of a ghost "Folder · 0" screen.
        let folder = match folder {
            Some(f) if !self.state.folders.iter().any(|x| x.id == f) => {
                self.central_view = CentralView::Dashboard(None);
                None
            }
            other => other,
        };

        // r4 perf-gui L2: derive the card order from the state_gen-keyed row
        // cache — same order as the old sorted_terminal_ids() by
        // construction — instead of a clone-sort + O(N²) meta finds per
        // painted frame.
        let ids: Vec<Uuid> = self
            .sidebar_rows_current()
            .iter()
            .filter(|t| match folder {
                Some(f) => t.folder == Some(f),
                None => true,
            })
            .map(|t| t.id)
            .collect();

        let scope_name = match folder {
            Some(f) => self
                .state
                .folders
                .iter()
                .find(|x| x.id == f)
                .map(|x| x.name.clone())
                .unwrap_or_else(|| "Folder".into()),
            None => "All terminals".into(),
        };

        // Header strip: Back + title + count. Spans the full central width
        // (§6.2 — the shrink-to-content chip read as floating debris). It
        // sits on the canvas (BG), not on SURFACE: a SURFACE band here fused
        // with the titlebar above into one heavy 76px slab.
        let hr = egui::Frame::new()
            .fill(BG)
            // 12 = the card grid's gutter: Back's left edge lines up with
            // the first card column instead of sitting 4px outside it.
            .inner_margin(Margin { left: 12, right: 12, top: 0, bottom: 0 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(40.0);
                ui.horizontal_centered(|ui| {
                    if ghost_button_auto(ui, "\u{2190} Back", TEXT_SECONDARY).clicked() {
                        self.leave_dashboard();
                    }
                    ui.add_space(4.0);
                    // Title + count as ONE single-line job: the two sizes
                    // share a baseline (two centered labels left the count
                    // floating high), and a long folder name ellipsizes
                    // instead of wrapping inside the fixed 40px strip.
                    let title_font = semibold(15.0);
                    let count_font = FontId::proportional(12.0);
                    let count = format!("  \u{B7} {}", ids.len());
                    let count_w = ui
                        .painter()
                        .layout_no_wrap(count.clone(), count_font.clone(), TEXT_MUTED)
                        .size()
                        .x;
                    let room = (ui.available_width() - count_w - 8.0).max(40.0);
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        &ellipsize_to_px(ui.painter(), &scope_name, &title_font, room),
                        0.0,
                        egui::TextFormat::simple(title_font, TEXT),
                    );
                    job.append(&count, 0.0, egui::TextFormat::simple(count_font, TEXT_MUTED));
                    ui.add(egui::Label::new(job).wrap_mode(egui::TextWrapMode::Extend));
                });
            });
        // No divider under the dashboard header (seamless doctrine).
        let _ = hr;

        let time = ui.input(|i| i.time);
        let mut clicked: Option<Uuid> = None;
        let mut restore: Option<Uuid> = None;
        let mut new_here = false;
        egui::ScrollArea::vertical()
            // Per scope: switching folders never inherits another view's
            // scroll offset.
            .id_salt(("dashboard-scroll", folder))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(12.0);
                // Cold start: before the first snapshot an empty list means
                // "not known yet" — no "No terminals yet" flash (polish-10's
                // latch, the same gate as the welcome card and the sidebar).
                if ids.is_empty() && self.first_snapshot_applied {
                    // The same grammar as the no-selection empty state: icon,
                    // title, one line, and the visible way forward (mouse-
                    // first — the old bare sentence was a dead end).
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.22).max(40.0));
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(48.0), Sense::hover());
                        draw_icon(ui.painter(), rect, Icon::Terminal, TEXT_FAINT);
                        ui.add_space(14.0);
                        ui.label(
                            RichText::new(if folder.is_some() {
                                "This folder is empty"
                            } else {
                                "No terminals yet"
                            })
                            .font(semibold(15.0))
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(if folder.is_some() {
                                "Start a terminal here, or drag one in from the sidebar."
                            } else {
                                "Start a terminal to see it here."
                            })
                            .size(13.0)
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(16.0);
                        let label = if folder.is_some() { "New terminal here" } else { "New terminal" };
                        if primary_button(ui, label, false, true).clicked() {
                            new_here = true;
                        }
                    });
                    return;
                }
                let gap = 12.0;
                let avail = (ui.available_width() - 2.0 * gap).max(200.0);
                let min_card = 300.0;
                let cols = (((avail + gap) / (min_card + gap)).floor() as usize).max(1);
                // Whole pixels: a fractional width left the gutters
                // alternating 12/13px and the card edges soft.
                let card_w = ((avail - gap * (cols as f32 - 1.0)) / cols as f32).floor();
                let card_h = 168.0;
                // Preview width in REAL monospace cells (the old 6.6px guess
                // cut rows short or let them run under the card's edge,
                // depending on the font and DPI).
                let mono_w = ui
                    .ctx()
                    .fonts_mut(|f| f.glyph_width(&FontId::monospace(11.0), 'm'))
                    .max(1.0);
                let max_chars = (((card_w - 2.0 * CARD_PAD_X) / mono_w).floor() as usize).max(4);

                ui.horizontal(|ui| {
                    ui.add_space(gap);
                    ui.vertical(|ui| {
                        // Rows step by exactly `gap` — the layout's own item
                        // spacing used to stack on top (16px between rows vs
                        // 12px between columns).
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for chunk in ids.chunks(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = gap;
                                for &id in chunk {
                                    match self.dashboard_card(ui, id, card_w, card_h, max_chars, time) {
                                        Some(CardAction::Select) => clicked = Some(id),
                                        Some(CardAction::Restore) => restore = Some(id),
                                        None => {}
                                    }
                                }
                            });
                            ui.add_space(gap);
                        }
                    });
                });
            });

        if new_here {
            self.open_launcher(ui.ctx(), folder);
        }
        if let Some(id) = restore {
            self.send(C2D::RestartTerminal { id });
        }
        if let Some(id) = clicked {
            self.select_terminal(id);
        }
    }

    /// One dashboard card. Returns what the click asked for, if anything.
    /// `&mut self` only for the preview cache write.
    pub(super) fn dashboard_card(
        &mut self,
        ui: &mut egui::Ui,
        id: Uuid,
        w: f32,
        h: f32,
        max_chars: usize,
        time: f64,
    ) -> Option<CardAction> {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
        // The card's interaction (and so its hover animation) is keyed on
        // the TERMINAL, not on its grid slot: a reorder, a delete or a
        // column-count change used to hand one card's hover state to
        // whichever card landed in its slot. The whole card is one click
        // target (select) — say so like every other clickable row.
        let resp = ui
            .interact(rect, Id::new(("dash-card", id)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        let hover_t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
        // Card body: background shift (hover brightens it) plus, on hover, a
        // soft lift shadow — depth, never a border stroke (seamless
        // doctrine). The shadow fades with the same hover curve.
        let fill = lerp_col(SURFACE, SURFACE_2, hover_t);
        if hover_t > 0.0 {
            let shadow = egui::epaint::Shadow {
                offset: [0, 4],
                blur: 18,
                spread: 0,
                color: Color32::from_black_alpha((90.0 * hover_t) as u8),
            };
            ui.painter()
                .add(shadow.as_shape(rect, CornerRadius::same(10)));
        }
        ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
        // Every line of card text is clipped to the card's inner column:
        // nothing (a wide-glyph name, a long cwd, a preview row) can run
        // past the rounded edge, whatever the font or DPI.
        let text_clip = Rect::from_min_max(
            rect.min,
            Pos2::new(rect.max.x - CARD_PAD_X + 4.0, rect.max.y),
        )
        .intersect(ui.clip_rect());
        let painter = ui.painter().with_clip_rect(text_clip);
        let text_w = (w - 2.0 * CARD_PAD_X).max(10.0);

        let meta = self.state.terminal(id);
        let name = meta.map(|m| m.name.as_str()).unwrap_or("(gone)");
        let act = meta
            .map(|m| self.activity_from_meta(m))
            .unwrap_or_else(|| self.activity_of(id));
        let dead = meta.map(|m| m.status) == Some(TermStatus::Dead);
        let asleep = meta.is_some_and(|m| m.asleep);
        let reconnecting = meta.is_some_and(|m| m.reconnecting);

        // Left-edge signal bar, the sidebar row's grammar (V-A / task #22):
        // NeedsYou wins the edge with a faint amber bar while latched, else
        // the user's color tag. Inset past the 10px corner radius so it
        // rides the card's straight edge. Untagged, settled cards: nothing.
        let edge = |wd: f32| {
            Rect::from_min_max(
                Pos2::new(rect.min.x, rect.min.y + 12.0),
                Pos2::new(rect.min.x + wd, rect.max.y - 12.0),
            )
        };
        if act == Activity::NeedsYou {
            painter.rect_filled(edge(2.0), CornerRadius::same(1), ATTENTION.gamma_multiply(0.55));
        } else if let Some(col) = tag_color(meta.and_then(|m| m.color_tag)) {
            painter.rect_filled(edge(3.0), CornerRadius::same(1), col);
        }

        // Header row: activity dot + name (asleep = the moon, S14; its bite
        // takes the card's hover-lerped fill). The dot's LEFT edge sits on
        // the text column (x+16), like every line below it.
        let dot_c = Pos2::new(rect.min.x + CARD_PAD_X + 4.0, rect.min.y + 18.0);
        match act {
            // Same dot grammar as the sidebar row (halo on the two live
            // signals), so a state reads identically on both surfaces.
            Activity::Working => {
                let pulse = 0.75 + 0.25 * (time as f32 * std::f32::consts::TAU).sin();
                painter.circle_filled(dot_c, 6.0, ACCENT.gamma_multiply(0.20 * pulse));
                painter.circle_filled(dot_c, 4.0, ACCENT.gamma_multiply(pulse));
            }
            Activity::Idle => {
                painter.circle_filled(dot_c, 4.0, TEXT_MUTED);
            }
            Activity::NeedsYou => {
                painter.circle_filled(dot_c, 6.0, ATTENTION.gamma_multiply(0.22));
                painter.circle_filled(dot_c, 4.0, ATTENTION);
            }
            Activity::Asleep => {
                draw_moon(&painter, dot_c, 4.5, TEXT_MUTED, fill);
            }
            Activity::Dead => {
                painter.circle_stroke(dot_c, 3.5, Stroke::new(1.5, TEXT_MUTED));
            }
        }
        // Name: ellipsized to its real pixel room (a char-count guess let
        // wide names run off the card). Asleep cards read dormant like the
        // sidebar row (S14/§7.1): muted, hover lifts only to secondary.
        let name_font = semibold(13.0);
        let name_x = rect.min.x + CARD_PAD_X + 16.0;
        let name_col = if asleep {
            lerp_col(TEXT_MUTED, TEXT_SECONDARY, hover_t)
        } else {
            TEXT
        };
        // The newest block: the command running now, or the last one run.
        let last_rec = self.blocks.get(&id).and_then(|b| b.recs.last());
        // Failure chip, header right (doctrine rule 3: success shows
        // nothing; a failure stays visible until the next command). The
        // history popup's grammar: `✕ code`, a bare `✕` for wide codes
        // (NTSTATUS, Ctrl+C) that would crowd the name.
        let mut name_right = rect.max.x - CARD_PAD_X;
        if let Some(code) = last_rec.and_then(|r| failure_code(r.end_off.is_some(), r.exit)) {
            let txt = if (-99..=999).contains(&code) {
                format!("\u{2715} {code}")
            } else {
                "\u{2715}".to_string()
            };
            let g = painter.layout_no_wrap(txt, FontId::proportional(11.0), DANGER);
            let pos = Pos2::new(name_right - g.size().x, rect.min.y + 18.0 - g.size().y / 2.0);
            name_right = pos.x - 10.0;
            painter.galley(pos, g, DANGER);
        }
        painter.text(
            Pos2::new(name_x, rect.min.y + 18.0),
            Align2::LEFT_CENTER,
            ellipsize_to_px(&painter, name, &name_font, (name_right - name_x).max(20.0)),
            name_font,
            name_col,
        );

        // Meta line (§6.2): `cwd · command` — the card names where it is
        // and what it is running / last ran (an open block IS the live
        // command: a running build used to show the one before it).
        // Omitted entirely when both are unknown. Each part is budgeted on
        // its own (the cwd to at most half the line), so the `·` and the
        // command's head always survive a long path.
        let small = FontId::proportional(11.0);
        let mut line_y = rect.min.y + 36.0;
        let meta_line = {
            // v0.1.1: the shared display rule (display_cwd) — POSIX-namespace
            // sessions never show a `C:\` string.
            let cwd = meta.map(|m| m.display_cwd()).filter(|c| !c.is_empty());
            let cmd = last_rec.map(|r| one_line(&r.cmd)).filter(|c| !c.is_empty());
            match (cwd, cmd) {
                (Some(c), Some(cmd)) => {
                    let head = format!(
                        "{} \u{B7} ",
                        ellipsize_to_px(&painter, &c, &small, text_w / 2.0)
                    );
                    let head_w = painter
                        .layout_no_wrap(head.clone(), small.clone(), TEXT_MUTED)
                        .size()
                        .x;
                    Some(head + &ellipsize_to_px(&painter, &cmd, &small, text_w - head_w))
                }
                (Some(c), None) => Some(ellipsize_to_px(&painter, &c, &small, text_w)),
                (None, Some(cmd)) => Some(ellipsize_to_px(&painter, &cmd, &small, text_w)),
                (None, None) => None,
            }
        };
        if let Some(m) = meta_line {
            // TEXT_MUTED, the app's subline color (sidebar, titlebar cwd):
            // TEXT_FAINT left the card's "where / what" line near-illegible.
            painter.text(
                Pos2::new(rect.min.x + CARD_PAD_X, line_y),
                Align2::LEFT_TOP,
                m,
                small.clone(),
                TEXT_MUTED,
            );
            line_y += 14.0;
        }

        // OSC title line (slides down when the meta line is present). A
        // shell that never set a title leaves the program path — noise, so
        // it is not shown (`informative_title`).
        let title = self.terms.get(&id).and_then(|b| b.title.clone());
        if let Some(t) = title.filter(|s| informative_title(s)) {
            painter.text(
                Pos2::new(rect.min.x + CARD_PAD_X, line_y),
                Align2::LEFT_TOP,
                ellipsize_to_px(&painter, &one_line(&t), &small, text_w),
                small,
                TEXT_SECONDARY,
            );
            line_y += 14.0;
        }

        // Preview: last non-blank grid rows, mono 11px. Composed text is
        // cached per card (see preview_key) — trim semantics identical:
        // trim_end + blank-row skip live in preview_lines, the per-line
        // max_chars cut (with a `…` on cut rows) here. The preview gets a
        // 4px breath under the text lines above it and only as many rows
        // as fit above the card's bottom padding — the NEWEST rows, so a
        // card with a meta line AND a title no longer runs its last row
        // into the bottom edge.
        let preview_top = (line_y + 4.0).max(rect.min.y + 54.0);
        if let Some(backend) = self.terms.get(&id) {
            let row_h = ui.ctx().fonts_mut(|f| f.row_height(&FontId::monospace(11.0)));
            let rows = preview_rows_fit(preview_top, rect.max.y - 12.0, row_h, 6);
            // The row count rides the cache key's width slot (rows <= 6 < 8),
            // so a card whose header grows a title line re-cuts its preview.
            let key = preview_key(backend, max_chars * 8 + rows);
            let ppp = ui.ctx().pixels_per_point().to_bits();
            let cache = self.previews.entry(id).or_default();
            if cache.key != Some(key) {
                cache.text = backend
                    .preview_lines(rows)
                    .iter()
                    .map(|l| clip_preview_line(l, max_chars))
                    .collect::<Vec<_>>()
                    .join("\n");
                cache.key = Some(key);
                cache.galley = None;
            }
            // r4 perf-gui L2: paint the stored galley — `painter.text` would
            // re-clone + re-hash the whole preview String per card per frame.
            // LEFT_TOP anchor ⇒ galley at pos is byte-identical placement.
            let galley = match &cache.galley {
                Some((p, g)) if *p == ppp => g.clone(),
                _ => {
                    let g = painter.layout_no_wrap(
                        cache.text.clone(),
                        FontId::monospace(11.0),
                        TEXT_MUTED,
                    );
                    cache.galley = Some((ppp, g.clone()));
                    g
                }
            };
            painter.galley(
                Pos2::new(rect.min.x + CARD_PAD_X, preview_top),
                galley,
                TEXT_MUTED,
            );
        }

        // Bottom-right status corner. A reconnecting card (ssh supervision
        // between attempts, or mid-attempt) says so quietly and offers no
        // Restore: its status flaps Dead/Running per attempt, which used to
        // blink the Restore in and out, and a click there would race the
        // supervision the sidebar row leaves alone.
        let corner_rect = |size: Vec2| {
            Rect::from_min_size(
                Pos2::new(rect.max.x - size.x - CARD_PAD_X, rect.max.y - size.y - 12.0),
                size,
            )
        };
        // Mask the preview under the corner label with the card's own fill
        // (invisible as a shape) so a long last row never runs beneath the
        // text. `alpha` follows the label's own fade, so it never pops.
        let mask = |rr: Rect, alpha: f32| {
            painter.rect_filled(
                rr.expand2(Vec2::new(8.0, 2.0)),
                CornerRadius::same(4),
                fill.gamma_multiply(alpha),
            );
        };
        let mut pressed_restore = false;
        if reconnecting {
            let galley = painter.layout_no_wrap(
                "reconnecting\u{2026}".to_string(),
                FontId::proportional(12.0),
                TEXT_MUTED,
            );
            let rr = corner_rect(galley.size());
            mask(rr, 1.0);
            painter.galley(rr.min, galley, TEXT_MUTED);
        } else if dead && (!asleep || hover_t > 0.02) {
            // Dead card: a ↻ Restore text-button bottom-right (§6.2) — text
            // that brightens, no box. ALWAYS visible on a plainly-dead card
            // (dead-relaunch fix a: a dead card is signal, not idle chrome —
            // doctrine rule 3 "failure … stays"); an asleep card (status Dead
            // + flag) is deliberate shelving, so its `↻ Wake` keeps the quiet
            // hover-reveal. The wire verb is the same RestartTerminal either
            // way (S3).
            let galley = painter.layout_no_wrap(
                if asleep { "\u{21BB} Wake" } else { "\u{21BB} Restore" }.to_string(),
                FontId::proportional(12.0),
                ACCENT,
            );
            let alpha = if asleep { (hover_t * 1.2).min(1.0) } else { 1.0 };
            let rr = corner_rect(galley.size());
            mask(rr, alpha);
            let hit = rr.expand(6.0);
            let over_restore = resp.hovered()
                && ui.ctx().pointer_latest_pos().is_some_and(|p| hit.contains(p));
            // A Restore click is pressed AND released on the label; a press
            // elsewhere on the card stays a Select.
            pressed_restore = over_restore
                && ui.input(|i| i.pointer.press_origin().is_some_and(|p| hit.contains(p)));
            let col = if over_restore { ACCENT_HOVER } else { ACCENT };
            painter.galley(rr.min, galley, col.gamma_multiply(alpha));
        }
        if resp.clicked() {
            if pressed_restore {
                return Some(CardAction::Restore);
            }
            return Some(CardAction::Select);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dim-wash gating (sleep-freeze): asleep states only — never a live or
    /// plainly-dead grid.
    #[test]
    fn asleep_wash_gates_on_presented_status() {
        assert!(asleep_wash(PresentedStatus::Asleep));
        assert!(asleep_wash(PresentedStatus::Sleeping));
        assert!(!asleep_wash(PresentedStatus::Running));
        assert!(!asleep_wash(PresentedStatus::Dead));
    }

    /// conhost's default title (the program path) is noise on a card; a
    /// title the shell or a program actually set is kept.
    #[test]
    fn informative_title_drops_the_default_program_path() {
        assert!(!informative_title(
            r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe"
        ));
        assert!(!informative_title(r"C:\Program Files\PowerShell\7\pwsh.exe"));
        assert!(!informative_title("/usr/bin/bash.exe"));
        assert!(!informative_title("cmd.exe"));
        assert!(!informative_title("   "));
        assert!(!informative_title(""));
        assert!(informative_title("vim README.md"));
        assert!(informative_title("Windows PowerShell"));
        assert!(informative_title("user@host: ~/src"));
        // A sentence that merely ends in a program name is a real title.
        assert!(informative_title("Installing setup.exe"));
    }

    /// Preview rows cut to the card width end in `…` and never exceed the
    /// cell budget; rows that fit are untouched.
    #[test]
    fn clip_preview_line_marks_cut_rows() {
        assert_eq!(clip_preview_line("short", 10), "short");
        assert_eq!(clip_preview_line("exactly10!", 10), "exactly10!");
        assert_eq!(clip_preview_line("abcdefghijk", 10), "abcdefghi\u{2026}");
        assert_eq!(clip_preview_line("abcdefghijk", 10).chars().count(), 10);
        assert_eq!(clip_preview_line("ab", 1), "\u{2026}");
        assert_eq!(clip_preview_line("ab", 0), "");
        // Char-based, not byte-based: multi-byte rows cut cleanly.
        assert_eq!(clip_preview_line("ééééé", 3), "éé\u{2026}");
    }

    /// Multi-line commands / titles flatten to one line; blank segments and
    /// CRLF pairs never leave double spaces.
    #[test]
    fn one_line_flattens_multiline_text() {
        assert_eq!(one_line("cargo build"), "cargo build");
        assert_eq!(one_line("for x in 1 2\ndo echo $x\ndone"), "for x in 1 2 do echo $x done");
        assert_eq!(one_line("a\r\n\r\n  b  \r\n"), "a b");
        assert_eq!(one_line("\n\n"), "");
    }

    /// The card's failure chip: closed AND non-zero only.
    #[test]
    fn failure_code_only_for_closed_nonzero_blocks() {
        assert_eq!(failure_code(true, Some(1)), Some(1));
        assert_eq!(failure_code(true, Some(-1073741510)), Some(-1073741510));
        assert_eq!(failure_code(true, Some(0)), None, "success shows nothing");
        assert_eq!(failure_code(true, None), None, "unknown exit shows nothing");
        assert_eq!(failure_code(false, Some(1)), None, "a running block is not a failure");
    }

    /// r2-09 (Neon #4): a click on a dead terminal relaunches it only when
    /// it is about nothing else.
    #[test]
    fn dead_click_relaunches_only_a_plain_body_click() {
        assert!(relaunch_on_click(true, true, true, false), "the plain body click");
        // r2-09 (integrated): the nested-remote witness for Tab.
        let chain = |cmds: &[&str]| crate::state::NestedChain {
            cmds: cmds.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert!(nested_chain_is_remote(Some(&chain(&["ssh ubuntu@vps-trader"]))));
        assert!(nested_chain_is_remote(Some(&chain(&["ssh ubuntu@vps-trader", "sudo su"]))));
        assert!(!nested_chain_is_remote(Some(&chain(&["sudo su"]))), "a local sudo su");
        assert!(!nested_chain_is_remote(None));
        assert!(!relaunch_on_click(false, true, true, false), "running / asleep / reconnecting");
        assert!(!relaunch_on_click(true, false, true, false), "a modifier click (Ctrl = link)");
        assert!(
            !relaunch_on_click(true, true, false, false),
            "the press closed an overlay or a menu, or cleared a selection"
        );
        assert!(
            !relaunch_on_click(true, true, true, true),
            "a block toolbar button (Copy output / Run again)"
        );
    }

    /// Preview row budget: what fits, capped, never zero.
    #[test]
    fn preview_rows_fit_caps_and_floors() {
        // 54..156 at 14px: 7 fit, capped to 6.
        assert_eq!(preview_rows_fit(54.0, 156.0, 14.0, 6), 6);
        // 68..156 at 16.5px: 5 fit (5.33).
        assert_eq!(preview_rows_fit(68.0, 156.0, 16.5, 6), 5);
        // A degenerate band still shows the newest row.
        assert_eq!(preview_rows_fit(150.0, 140.0, 14.0, 6), 1);
        assert_eq!(preview_rows_fit(0.0, 100.0, 0.0, 6), 6);
    }
}
