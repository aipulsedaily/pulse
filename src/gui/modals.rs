//! Modal dialogs: the Modal enum + show_modal (+ their two private
//! helpers, show_dialog / dialog_input — all consumers live here).
//! Zero-behavior split from gui/mod.rs.

use super::*;

/// The dialog card's padding. egui's default modal frame is `Frame::popup`
/// (6px menu margin, 6px menu radius): dialog text and the footer buttons
/// sat 6px from the card's edge. A dialog breathes like a card instead.
const DIALOG_MARGIN: Margin = Margin {
    left: 22,
    right: 22,
    top: 18,
    bottom: 18,
};
/// The one gap between a dialog's content and its button row.
const FOOTER_GAP: f32 = 20.0;
/// Body copy: 13px secondary text with a reading line height (multi-line
/// consent/sleep copy was set at the font's tight default leading).
const BODY_SIZE: f32 = 13.0;
const BODY_LINE_H: f32 = 19.0;

/// Centered dialog with dimmed, input-blocking backdrop. Esc or a click
/// outside closes it (via `should_close`).
fn show_dialog<R>(
    ctx: &egui::Context,
    title: &str,
    width: f32,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::ModalResponse<R> {
    // Fade-in (V6): alpha ramp over ~120ms — of the WHOLE dialog: the dim
    // backdrop and the card (fill + shadow) ramp with the content, instead
    // of popping in at full strength around fading text.
    let t = ctx.animate_bool_with_time(Id::new("tc-dialog-fade"), true, 0.12);
    if t < 1.0 {
        ctx.request_repaint();
    }
    let style = ctx.global_style();
    let mut shadow = style.visuals.popup_shadow;
    shadow.color = shadow.color.gamma_multiply(t);
    let frame = egui::Frame::popup(&style)
        .inner_margin(DIALOG_MARGIN)
        .corner_radius(style.visuals.window_corner_radius)
        .fill(style.visuals.window_fill.gamma_multiply(t))
        .shadow(shadow);
    // Never wider than the window (a half-screen window at 150-200% DPI).
    let room = ctx.content_rect().width()
        - 48.0
        - f32::from(DIALOG_MARGIN.left + DIALOG_MARGIN.right);
    let width = width.min(room.max(260.0));
    egui::Modal::new(egui::Id::new("tc-dialog"))
        .backdrop_color(Color32::from_black_alpha((100.0 * t) as u8))
        .frame(frame)
        .show(ctx, |ui| {
            ui.multiply_opacity(t);
            ui.set_width(width);
            ui.label(RichText::new(title).font(semibold(15.0)).color(TEXT));
            ui.add_space(10.0);
            content(ui)
        })
}

/// A dialog's body paragraph (one look for every dialog).
fn dialog_body(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(
        RichText::new(text)
            .size(BODY_SIZE)
            .line_height(Some(BODY_LINE_H))
            .color(TEXT_SECONDARY),
    );
}

/// The right-aligned button row, a fixed gap below the content (the
/// dialogs used 16 or 20 at random).
fn dialog_footer(ui: &mut egui::Ui, buttons: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(FOOTER_GAP);
    ui.with_layout(Layout::right_to_left(Align::Center), buttons);
}

/// An inset well for previews and lists inside a dialog (paste lines, the
/// files of a drop, the terminals a folder sleep takes): the input fill
/// (D29), so it reads as content set into the card — a background shift,
/// never a border.
fn dialog_well<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(ui.visuals().extreme_bg_color)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            add(ui)
        })
        .inner
}

/// A dialog checkbox, painted: a 16px rounded box and a 13px label, the
/// whole row clickable. egui's native checkbox inherits the global 8px
/// widget radius (a circle that reads as a radio button) and a SURFACE_2
/// rest fill that all but vanishes on the SURFACE_3 dialog card.
fn dialog_checkbox(ui: &mut egui::Ui, checked: &mut bool, label: &str) -> egui::Response {
    const BOX: f32 = 16.0;
    const GAP: f32 = 9.0;
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(BODY_SIZE),
        TEXT_SECONDARY,
    );
    let size = Vec2::new(BOX + GAP + galley.size().x, BOX.max(galley.size().y).max(22.0));
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
        resp.mark_changed();
    }
    let on = *checked;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, label));
    let t = ui.ctx().animate_bool_with_time(resp.id, resp.hovered(), HOVER_T);
    let boxr = Rect::from_center_size(Pos2::new(rect.min.x + BOX / 2.0, rect.center().y), Vec2::splat(BOX));
    let p = ui.painter();
    let fill = if on {
        if t > 0.5 { ACCENT_HOVER } else { ACCENT }
    } else {
        SURFACE_4
    };
    p.rect_filled(boxr, CornerRadius::same(4), fill);
    if !on {
        // A touch lighter than SURFACE_4 at rest (the empty box must read
        // on the SURFACE_3 card), lighter again on hover.
        let lift = 8.0 + 14.0 * t;
        p.rect_filled(boxr, CornerRadius::same(4), Color32::from_white_alpha(lift as u8));
    }
    if on {
        let c = boxr.center();
        p.add(egui::Shape::line(
            vec![c + Vec2::new(-3.6, 0.2), c + Vec2::new(-1.0, 2.8), c + Vec2::new(3.8, -2.6)],
            Stroke::new(1.8, ON_ACCENT),
        ));
    }
    let text_col = if t > 0.5 { TEXT } else { TEXT_SECONDARY };
    p.galley_with_override_text_color(
        Pos2::new(boxr.max.x + GAP, rect.center().y - galley.size().y / 2.0),
        galley,
        text_col,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Styled single-line dialog input (D29). Returns whether Enter submitted
/// it: the field's own Enter (egui's singleline `lost_focus` + Enter
/// idiom), not an Enter pressed anywhere while the dialog is up.
fn dialog_input(ui: &mut egui::Ui, text: &mut String, hint: &str) -> bool {
    let resp = ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .desired_width(f32::INFINITY)
            .font(FontId::proportional(13.0))
            .margin(Margin::symmetric(10, 8)),
    );
    let submitted = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    // The dialog's one field owns the keyboard (re-requesting focus the
    // field already has is a no-op, so an IME composition is untouched).
    resp.request_focus();
    submitted
}

/// R15-E (Astra 5, with B1): the holder instance a session row shows: the
/// `inst` of the holder's own `ls` record the row was built from (`raw`).
/// None when the record names none (or does not parse).
pub(crate) fn row_instance(s: &crate::protocol::CtlRemoteSession) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(&s.raw).ok()?;
    v["inst"].as_str().filter(|i| !i.is_empty()).map(str::to_string)
}

/// R15-E (Astra 5): the End request for the row the user confirmed: it
/// names that row's session AND the holder instance the row showed, so the
/// daemon ends that very holder (R14 sent the session alone, and the daemon
/// chose an instance from whatever was listed last).
pub(crate) fn remote_end_for(tab: Uuid, s: &crate::protocol::CtlRemoteSession) -> C2D {
    C2D::RemoteEnd { id: tab, session: s.session.clone(), inst: row_instance(s) }
}

/// The "End it" confirmation key of a row: its session and instance.
fn confirm_key(s: &crate::protocol::CtlRemoteSession) -> String {
    format!("{} {}", s.session, row_instance(s).unwrap_or_default())
}

// The NewTerminal form modal and the Import modal are DELETED (selector spec
// §4.7/D3): creation is the split-+ instant spawn or the launcher palette;
// claude-session import is a launcher section.
// The rename modals are DELETED too (task #22 / §5.4): renaming is inline —
// a borderless TextEdit in place of the name galley (sidebar row or top-bar
// title), Enter/blur commits, Esc/empty cancels.
pub(super) enum Modal {
    ConfirmDeleteTerminal(Uuid),
    ConfirmDeleteFolder(Uuid),
    NewFolder(String),
    /// SLEEP S8: single-terminal sleep whose gate tripped — the modal names
    /// the open block / flowing output. Idle sleeps never see a modal.
    ConfirmSleep(Uuid),
    /// SLEEP S8: folder sleep is ALWAYS confirmed (the blind bulk act) —
    /// the modal lists every presented-Running member by name + what it's
    /// doing. Confirming carries force semantics (§8.1).
    ConfirmSleepFolder(Uuid),
    /// QOL §5: a raw-path paste tripped the safety gate (multi-line/huge
    /// into a non-bracketed shell). Confirm re-encodes at send time;
    /// the checkbox clears `Prefs.paste_warn`.
    ConfirmPaste {
        id: Uuid,
        text: String,
        dont_warn: bool,
    },
    /// ssh-drop §4: first-ever ssh drop — consent before anything connects.
    /// The batch itself waits in `App.pending_ssh_drop`.
    SshDropConsent,
    /// Attribution Layer 3: per-host opt-in for the remote claude-session
    /// tracker hook, shown on the FIRST claude use in an ssh terminal to a
    /// host with no recorded verdict. The pending host/terminal waits in
    /// `App.pending_claude_hook`.
    ClaudeHookConsent,
    /// Codex attribution (task #30): consent for the codex session hook —
    /// local (Windows/WSL ~/.codex) or a remote ssh host. The pending lane
    /// waits in `App.pending_codex_hook`.
    CodexHookConsent,
    /// E2: the held sessions on terminal `id`'s host (orphans included).
    /// `list` None = asked, not answered yet. `confirm_end` = the session
    /// whose End was clicked once (the second click ends it).
    RemoteSessions {
        id: Uuid,
        host: String,
        list: Option<Vec<crate::protocol::CtlRemoteSession>>,
        error: String,
        /// K10: the host could not list everything (why).
        incomplete: String,
        confirm_end: Option<String>,
    },
}

/// The session list's content width: rows are exactly this wide (never
/// the available width — that would grow the auto-sized dialog).
const SESSIONS_W: f32 = 460.0;

/// "3h" / "12m" / "40s" — how long ago a session's last client left.
fn ago(s: u64) -> String {
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=172_799 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

impl App {
    pub(super) fn show_modal(&mut self, ctx: &egui::Context) {
        // Settings-spec G9: one overlay at a time. While the settings dialog
        // is open a queued modal simply waits (the consent scans gate on
        // `modal.is_some()`, so nothing re-queues meanwhile); it shows the
        // frame after settings closes.
        if self.settings.is_some() {
            ctx.animate_bool_with_time(Id::new("tc-dialog-fade"), false, 0.0);
            return;
        }
        let Some(mut modal) = self.modal.take() else {
            // No modal: keep the fade animation reset so the next one scales in.
            ctx.animate_bool_with_time(Id::new("tc-dialog-fade"), false, 0.0);
            return;
        };
        let mut keep = true;
        let mut actions: Vec<C2D> = Vec::new();

        match &mut modal {
            Modal::RemoteSessions { id, host, list, error, incomplete, confirm_end } => {
                let tab = *id;
                let title = if host.is_empty() { "Sessions on this host".to_string() } else { format!("Sessions on {}", middle_ellipsize(host, 40)) };
                let mut select: Option<Uuid> = None;
                // The list arrives later and changes the dialog's size: keep it
                // laid out (and centred) on its real size.
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                let mr = show_dialog(ctx, &title, SESSIONS_W, |ui| {
                    match list.as_ref() {
                        None => {
                            // Busy reads as busy: the toast spinner beside
                            // the words (the dialog repaints at 10Hz here).
                            ui.horizontal(|ui| {
                                let (g, _) = ui.allocate_exact_size(Vec2::new(14.0, 18.0), Sense::hover());
                                let time = ui.input(|i| i.time);
                                toast::spinner(ui.painter(), g.center(), 5.0, time, TEXT_MUTED);
                                ui.label(RichText::new("Asking the host\u{2026}").size(13.0).color(TEXT_MUTED));
                            });
                        }
                        Some(v) if v.is_empty() && error.is_empty() && incomplete.is_empty() => {
                            ui.label(RichText::new("No sessions are running there.").size(13.0).color(TEXT_SECONDARY));
                        }
                        Some(v) if v.is_empty() => {}
                        Some(v) => {
                            // Rows are SESSIONS_W, or the dialog's width when a
                            // narrow window clamped it.
                            let row_w = SESSIONS_W.min(ui.available_width());
                            egui::ScrollArea::vertical().max_height(320.0).max_width(row_w).auto_shrink([true, true]).show(ui, |ui| {
                                for s in v {
                                    // One quiet line per session, the full width
                                    // of the dialog: who it belongs to, its
                                    // state; the actions show on hover in the
                                    // row's right end — never over its text.
                                    let who = match s.owner {
                                        Some(o) if o == tab => "this terminal".to_string(),
                                        Some(o) => self.state.terminal(o).map(|t| t.name.clone()).unwrap_or_else(|| "a terminal here".into()),
                                        None if s.adoptable => "from this PC \u{b7} no terminal".to_string(),
                                        None => "from another PC".to_string(),
                                    };
                                    let state = match (s.attached, s.detached_s) {
                                        (true, _) => "attached".to_string(),
                                        (false, Some(d)) => format!("detached {}", ago(d)),
                                        (false, None) => "detached".to_string(),
                                    };
                                    let busy = if s.idle_prompt { "at a prompt" } else { "running something" };
                                    let (row, _) = ui.allocate_exact_size(egui::vec2(row_w, 32.0), egui::Sense::hover());
                                    let hovered = ui.rect_contains_pointer(row);
                                    // R15-E: the confirmation is of THIS row: its
                                    // session AND the instance it showed.
                                    let sure = confirm_end.as_deref() == Some(confirm_key(s).as_str());
                                    // The row under the pointer (or armed for
                                    // End) lifts a step, so the hover-revealed
                                    // actions visibly belong to it.
                                    let lift = ui.ctx().animate_bool_with_time(
                                        Id::new(("tc-session-row", confirm_key(s))),
                                        hovered || sure,
                                        HOVER_T,
                                    );
                                    if lift > 0.0 {
                                        ui.painter().rect_filled(row, CornerRadius::same(8), OV_HOVER.gamma_multiply(lift));
                                    }
                                    let actions_w = if hovered || sure { 150.0 } else { 0.0 };
                                    let text_rect = egui::Rect::from_min_max(egui::pos2(row.min.x + 10.0, row.min.y), egui::pos2(row.max.x - actions_w, row.max.y));
                                    let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect).layout(Layout::left_to_right(Align::Center)));
                                    text_ui.set_clip_rect(text_rect);
                                    // Elided, never sliced mid-glyph by the clip
                                    // when the hover actions take the row's end.
                                    text_ui.add(egui::Label::new(RichText::new(&who).size(13.0).color(TEXT)).truncate());
                                    text_ui.add(egui::Label::new(RichText::new(format!("{state} \u{b7} {busy}")).size(12.0).color(TEXT_MUTED)).truncate());
                                    if hovered || sure {
                                        let act_rect = egui::Rect::from_min_max(egui::pos2(row.max.x - actions_w, row.min.y), egui::pos2(row.max.x - 2.0, row.max.y));
                                        let mut actions_ui = ui.new_child(egui::UiBuilder::new().max_rect(act_rect).layout(Layout::right_to_left(Align::Center)));
                                        let end_label = if sure { "End it" } else { "End" };
                                        let end_col = if sure { DANGER_HOVER } else { TEXT_MUTED };
                                        if ghost_button_auto(&mut actions_ui, end_label, end_col).clicked() {
                                            if sure {
                                                actions.push(remote_end_for(tab, s));
                                                *confirm_end = None;
                                            } else {
                                                *confirm_end = Some(confirm_key(s));
                                            }
                                        }
                                        // (The button is drawn by the guard, after the
                                        // condition that shows it: exactly when it is.)
                                        match s.owner {
                                            Some(o) if o != tab && ghost_button_auto(&mut actions_ui, "Open", TEXT_SECONDARY).clicked() => {
                                                select = Some(o);
                                            }
                                            None if s.adoptable && ghost_button_auto(&mut actions_ui, "Attach", ACCENT).clicked() => {
                                                actions.push(C2D::RemoteAdopt { id: tab, session: s.session.clone() });
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            });
                        }
                    }
                    if !incomplete.is_empty() {
                        // K10: honest — the list is not all of them.
                        ui.add_space(8.0);
                        ui.label(RichText::new(format!("The host could not list every session: {incomplete}")).size(12.0).color(TEXT_SECONDARY));
                    }
                    if !error.is_empty() {
                        // Honest: what failed, not an empty list.
                        ui.add_space(8.0);
                        ui.label(RichText::new(format!("Could not read the host's sessions: {error}")).size(12.0).color(TEXT_SECONDARY));
                    }
                    dialog_footer(ui, |ui| {
                        if ghost_button_auto(ui, "Close", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
                if let Some(o) = select {
                    self.select_terminal(o);
                    keep = false;
                }
                if actions.iter().any(|a| matches!(a, C2D::RemoteEnd { .. } | C2D::RemoteAdopt { .. })) {
                    // Busy until the host answers with the fresh list.
                    *list = None;
                }
            }
            Modal::NewFolder(name) => {
                let mr = show_dialog(ctx, "New folder", 440.0, |ui| {
                    let enter = dialog_input(ui, name, "Folder name");
                    let valid = !name.trim().is_empty();
                    dialog_footer(ui, |ui| {
                        if primary_button(ui, "Create", false, valid).clicked() || (enter && valid) {
                            actions.push(C2D::CreateFolder {
                                name: name.trim().to_string(),
                            });
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
            }
            Modal::ConfirmDeleteTerminal(id) => 'arm: {
                let id = *id;
                // Gone meanwhile (deleted from pulse-ctl or another
                // window): nothing is left to confirm — close, rather than
                // ask about an empty name.
                let Some(name) = self.state.terminal(id).map(|t| middle_ellipsize(&t.name, 40)) else {
                    keep = false;
                    break 'arm;
                };
                let mr = show_dialog(ctx, "Delete terminal", 440.0, |ui| {
                    dialog_body(
                        ui,
                        format!(
                            "Delete \u{201C}{name}\u{201D}? The process is killed and its saved scrollback is erased."
                        ),
                    );
                    dialog_footer(ui, |ui| {
                        if primary_button(ui, "Delete", true, true).clicked() {
                            // Move selection to a neighbor before it vanishes so
                            // the user isn't dumped to the empty state. This
                            // deliberately bypasses select_terminal (to dodge
                            // its other side effects), so the two cross-terminal
                            // panels it would drop must be cleared inline (B1):
                            // stale search matches otherwise drive the counter,
                            // Enter-stepping, and the current-match highlight
                            // on the WRONG terminal.
                            if self.selected == Some(id) {
                                self.selected = self.neighbor_of(id);
                                self.search = None;
                                self.blocks_panel = None;
                            }
                            actions.push(C2D::DeleteTerminal { id });
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
            }
            Modal::ConfirmSleep(id) => 'arm: {
                let id = *id;
                let Some(name) = self.state.terminal(id).map(|t| middle_ellipsize(&t.name, 40)) else {
                    keep = false; // gone meanwhile: nothing to confirm
                    break 'arm;
                };
                // Re-read the evidence at paint time — the block may have
                // closed while the modal sat open; the copy stays honest.
                let evidence = match self.sleep_gate_evidence(id) {
                    Some(SleepEvidence::OpenBlock(cmd)) => {
                        format!("\u{201C}{}\u{201D} is still running.", middle_ellipsize(&cmd, 48))
                    }
                    Some(SleepEvidence::OutputFlowing) => "Output is still flowing.".to_string(),
                    None => String::new(),
                };
                let mr = show_dialog(ctx, "Sleep terminal", 460.0, |ui| {
                    let body = if evidence.is_empty() {
                        format!(
                            "Sleep \u{201C}{name}\u{201D}? Its processes are killed to free memory; \
                             scrollback, blocks and resume identity are kept, and Wake restores it."
                        )
                    } else {
                        format!(
                            "{evidence} Sleeping kills the process tree mid-command — the journal \
                             keeps what has streamed (a Claude mid-response resumes from its last \
                             saved message), and Wake restores \u{201C}{name}\u{201D}."
                        )
                    };
                    dialog_body(ui, body);
                    dialog_footer(ui, |ui| {
                        if primary_button(ui, "Sleep", false, true).clicked() {
                            actions.push(C2D::SleepTerminal { id });
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
            }
            Modal::ConfirmSleepFolder(fid) => 'arm: {
                let fid = *fid;
                let Some(fname) = self
                    .state
                    .folders
                    .iter()
                    .find(|f| f.id == fid)
                    .map(|f| middle_ellipsize(&f.name, 40))
                else {
                    keep = false; // gone meanwhile: nothing to confirm
                    break 'arm;
                };
                // The target list: every presented-Running member (S16) —
                // name + what it's doing (open-block cmd in danger red, else
                // the OSC title, muted). Moon-marked members are omitted.
                let members: Vec<(String, Option<String>, bool)> = self
                    .state
                    .terminals
                    .iter()
                    .filter(|t| {
                        t.folder == Some(fid)
                            && presented_status(t.status, t.asleep) == PresentedStatus::Running
                    })
                    .map(|t| {
                        let open = self
                            .blocks
                            .get(&t.id)
                            .and_then(|b| b.recs.iter().rev().find(|r| r.end_off.is_none()))
                            .map(|r| r.cmd.clone());
                        let busy = open.is_some();
                        let doing = open.or_else(|| {
                            self.terms
                                .get(&t.id)
                                .and_then(|b| b.title.clone())
                                .filter(|s| !s.is_empty())
                        });
                        (t.name.clone(), doing, busy)
                    })
                    .collect();
                let n = members.len();
                let mr = show_dialog(ctx, "Sleep folder", 480.0, |ui| {
                    dialog_body(
                        ui,
                        format!(
                            "Sleep every running terminal in \u{201C}{fname}\u{201D}? Processes are \
                             killed to free memory; scrollback, blocks and resume identity are \
                             kept, and Wake all restores them."
                        ),
                    );
                    ui.add_space(12.0);
                    if members.is_empty() {
                        ui.label(
                            RichText::new("No running terminals in this folder.")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    } else {
                        // The targets sit in one inset well; a big folder
                        // scrolls inside it instead of growing the dialog
                        // past the window.
                        dialog_well(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(220.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    for (name, doing, busy) in &members {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(middle_ellipsize(name, 28))
                                                    .size(13.0)
                                                    .color(TEXT),
                                            );
                                            if let Some(d) = doing {
                                                // What it is doing takes the
                                                // rest of the row, elided at
                                                // its end (no overflow).
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(d)
                                                            .font(FontId::monospace(12.0))
                                                            .color(if *busy { DANGER } else { TEXT_MUTED }),
                                                    )
                                                    .truncate(),
                                                );
                                            }
                                        });
                                    }
                                });
                        });
                    }
                    dialog_footer(ui, |ui| {
                        if primary_button(
                            ui,
                            &format!("Sleep {n} terminal{}", if n == 1 { "" } else { "s" }),
                            false,
                            n > 0,
                        )
                        .clicked()
                        {
                            actions.push(C2D::SleepFolder { folder: fid });
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
            }
            Modal::ConfirmDeleteFolder(id) => 'arm: {
                let id = *id;
                let Some(name) = self
                    .state
                    .folders
                    .iter()
                    .find(|f| f.id == id)
                    .map(|f| middle_ellipsize(&f.name, 40))
                else {
                    keep = false; // gone meanwhile: nothing to confirm
                    break 'arm;
                };
                let mr = show_dialog(ctx, "Delete folder", 440.0, |ui| {
                    dialog_body(
                        ui,
                        format!(
                            "Delete folder \u{201C}{name}\u{201D}? Its terminals are kept and moved to Ungrouped."
                        ),
                    );
                    dialog_footer(ui, |ui| {
                        if primary_button(ui, "Delete", true, true).clicked() {
                            actions.push(C2D::DeleteFolder { id });
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
            }
            Modal::ConfirmPaste { id, text, dont_warn } => {
                // QOL §5: the raw-path paste gate tripped — this shell has no
                // bracketed paste, so every line RUNS as it arrives. Preview
                // first, confirm explicitly; the encoding decision is remade
                // at send time (P5 — the mode may have flipped meanwhile).
                let id = *id;
                let lines: Vec<&str> = text.lines().collect();
                let n = lines.len().max(1);
                let more = lines.len().saturating_sub(3);
                // Characters, not UTF-8 bytes (an accented or CJK line
                // over-counted 2-3x).
                let chars = text.chars().count();
                let mut confirm = false;
                let mr = show_dialog(ctx, "Paste into terminal", 460.0, |ui| {
                    dialog_body(
                        ui,
                        if n > 1 {
                            format!(
                                "This shell runs each line the moment it arrives \u{2014} \
                                 paste {n} lines?"
                            )
                        } else if text.ends_with(['\n', '\r']) {
                            // One line that ends in a newline RUNS on arrival
                            // too: the prompt must say so, not "characters".
                            "This line ends in a newline, so the shell runs it the \
                             moment it arrives \u{2014} paste it?"
                                .to_string()
                        } else {
                            format!("Paste {chars} characters into the shell?")
                        },
                    );
                    ui.add_space(10.0);
                    // The preview reads as code: monospace in an inset well.
                    dialog_well(ui, |ui| {
                        for l in lines.iter().take(3) {
                            ui.label(
                                RichText::new(middle_ellipsize(l, 56))
                                    .font(FontId::monospace(12.0))
                                    .color(TEXT),
                            );
                        }
                        if more > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "+{more} more line{}",
                                    if more == 1 { "" } else { "s" }
                                ))
                                .size(12.0)
                                .color(TEXT_MUTED),
                            );
                        }
                    });
                    ui.add_space(14.0);
                    dialog_checkbox(ui, dont_warn, "Don't warn again");
                    dialog_footer(ui, |ui| {
                        if primary_button(ui, "Paste", false, true).clicked() {
                            confirm = true;
                            keep = false;
                        }
                        ui.add_space(8.0);
                        if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                            keep = false;
                        }
                    });
                });
                if mr.should_close() {
                    keep = false;
                }
                if confirm {
                    if *dont_warn {
                        self.prefs.paste_warn = false;
                        self.save_prefs();
                    }
                    let t = text.clone();
                    self.send_paste(id, &t);
                }
            }
            Modal::SshDropConsent => {
                // ssh-drop §4: consent BEFORE anything connects. The batch
                // waits in pending_ssh_drop; the host is re-read at paint
                // time (program/args are static per terminal, P6 D1).
                let host = self.pending_ssh_drop.as_ref().and_then(|p| {
                    self.state.terminal(p.terminal).and_then(|t| {
                        match shell_family(&t.kind, &t.program, &t.args) {
                            ShellFamily::Ssh { host } => Some(host),
                            _ => None,
                        }
                    })
                });
                match (host, self.pending_ssh_drop.take()) {
                    (Some(host), Some(mut pending)) => {
                        let names: Vec<String> = pending
                            .paths
                            .iter()
                            .map(|p| {
                                p.file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_default()
                            })
                            .collect();
                        let n = names.len();
                        let mut go = false;
                        let mr = show_dialog(ctx, &format!("Upload to {}?", middle_ellipsize(&host, 40)), 460.0, |ui| {
                            let body = if n == 1 {
                                format!(
                                    "This will copy \u{201C}{}\u{201D} to {host} over SFTP, \
                                     into ~/.tc-drops on that host, then paste the remote \
                                     path into the terminal. Continue?",
                                    names[0]
                                )
                            } else {
                                format!(
                                    "This will copy {n} files to {host} over SFTP, into \
                                     ~/.tc-drops on that host, then paste the remote paths \
                                     into the terminal. Continue?"
                                )
                            };
                            dialog_body(ui, body);
                            if n > 1 {
                                ui.add_space(10.0);
                                dialog_well(ui, |ui| {
                                    for name in names.iter().take(5) {
                                        ui.label(
                                            RichText::new(middle_ellipsize(name, 52))
                                                .size(12.0)
                                                .color(TEXT_SECONDARY),
                                        );
                                    }
                                    if n > 5 {
                                        // The same "+N more" form as the
                                        // paste preview and the toasts.
                                        ui.label(
                                            RichText::new(format!("+{} more", n - 5))
                                                .size(12.0)
                                                .color(TEXT_MUTED),
                                        );
                                    }
                                });
                            }
                            ui.add_space(14.0);
                            dialog_checkbox(ui, &mut pending.dont_ask_again, "Never show this again");
                            dialog_footer(ui, |ui| {
                                if primary_button(ui, "Continue", false, true).clicked() {
                                    go = true;
                                    keep = false;
                                }
                                ui.add_space(8.0);
                                if ghost_button_auto(ui, "Cancel", TEXT_SECONDARY).clicked() {
                                    keep = false;
                                }
                            });
                        });
                        if mr.should_close() {
                            keep = false;
                        }
                        if go {
                            if pending.dont_ask_again {
                                self.prefs.ssh_drop_skip_consent = true;
                                self.save_prefs();
                            }
                            self.enqueue_ssh_drop(pending.terminal, pending.paths);
                        } else if keep {
                            self.pending_ssh_drop = Some(pending);
                        }
                        // Cancel/Esc: the pending batch stays dropped —
                        // no upload, nothing pasted, no toast (§4: the
                        // user just said no; a toast would nag).
                    }
                    _ => {
                        // Terminal vanished / nothing pending: close silently.
                        keep = false;
                    }
                }
            }
            Modal::ClaudeHookConsent => {
                // Attribution Layer 3 §UX: per-host opt-in, asked once on
                // the first claude use in an ssh terminal to this host.
                // Yes/No persist the verdict; the checkbox applies the SAME
                // answer to all future hosts. Esc persists nothing (asked
                // again next run, not this one).
                match self.pending_claude_hook.take() {
                    Some(mut pending) => {
                        let host = pending.host.clone();
                        let terminal = pending.terminal;
                        let mut verdict: Option<bool> = None;
                        let mr = show_dialog(
                            ctx,
                            &format!("Add Claude Code session tracker to {}?", middle_ellipsize(&host, 32)),
                            460.0,
                            |ui| {
                                dialog_body(
                                    ui,
                                    format!(
                                        "This installs a small hook script on {host} \
                                         (~/.tc/claude-hook.sh, plus two entries merged \
                                         into ~/.claude/settings.json) so Claude Code \
                                         reports its live session id to this terminal. \
                                         Enables exact conversation restore — /clear and \
                                         /resume included — for Claude sessions on this \
                                         host."
                                    ),
                                );
                                ui.add_space(12.0);
                                dialog_checkbox(
                                    ui,
                                    &mut pending.always,
                                    "Use this answer for every future host",
                                );
                                dialog_footer(ui, |ui| {
                                    if primary_button(ui, "Yes, add it", false, true).clicked() {
                                        verdict = Some(true);
                                        keep = false;
                                    }
                                    ui.add_space(8.0);
                                    if ghost_button_auto(ui, "No", TEXT_SECONDARY).clicked() {
                                        verdict = Some(false);
                                        keep = false;
                                    }
                                });
                            },
                        );
                        if mr.should_close() {
                            keep = false;
                        }
                        match verdict {
                            Some(yes) => {
                                self.prefs.claude_hook_hosts.insert(host.clone(), yes);
                                if pending.always {
                                    self.prefs.claude_hook_all = Some(yes);
                                }
                                self.save_prefs();
                                if yes {
                                    self.start_claude_hook_install(ctx, terminal, host);
                                } else {
                                    self.claude_hook_dismissed.insert(host);
                                }
                            }
                            None if keep => {
                                self.pending_claude_hook = Some(pending);
                            }
                            None => {
                                // Esc/close: no verdict recorded — don't
                                // re-open this run, ask again next run.
                                self.claude_hook_dismissed.insert(host);
                            }
                        }
                    }
                    None => {
                        keep = false;
                    }
                }
            }
            Modal::CodexHookConsent => {
                // Codex attribution §UX: asked once per lane on the first
                // codex use. R4-F6: the Windows lane persists its own verdict
                // (codex_hook_local); each WSL distro persists a per-distro
                // verdict, with the checkbox widening to all-WSL
                // (codex_hook_wsl); ssh lanes are per-host with the checkbox
                // widening to all-hosts. Writes mirror labels exactly.
                match self.pending_codex_hook.take() {
                    Some(mut pending) => {
                        let lane = pending.lane.clone();
                        let terminal = pending.terminal;
                        let key = lane.key();
                        let label = middle_ellipsize(&codex_key_label(&key), 32);
                        let title = if lane.is_local() {
                            format!("Enable Codex session tracking on {label}?")
                        } else {
                            format!("Add Codex session tracker to {label}?")
                        };
                        let (target, always_label) = match &lane {
                            CodexLane::LocalWindows => (
                                "~/.codex/hooks.json (plus one trust entry in \
                                 ~/.codex/config.toml)",
                                "Use this answer for WSL distros too",
                            ),
                            CodexLane::LocalWsl { .. } => (
                                "~/.codex/hooks.json + trust entry, plus a small hook \
                                 script (~/.tc/codex-hook.sh) in that distro",
                                "Use this answer for every WSL distro",
                            ),
                            CodexLane::Ssh { .. } => (
                                "a small hook script (~/.tc/codex-hook.sh) plus a merged \
                                 ~/.codex/hooks.json + trust entry on that host",
                                "Use this answer for every future host",
                            ),
                        };
                        let mut verdict: Option<bool> = None;
                        let mr = show_dialog(ctx, &title, 460.0, |ui| {
                            dialog_body(
                                ui,
                                format!(
                                    "This adds {target} so Codex reports its live session id \
                                     to this terminal. Enables exact session restore across \
                                     close/reboot — in-TUI /resume, /new and /fork included."
                                ),
                            );
                            ui.add_space(12.0);
                            dialog_checkbox(ui, &mut pending.always, always_label);
                            dialog_footer(ui, |ui| {
                                if primary_button(ui, "Yes, enable it", false, true).clicked() {
                                    verdict = Some(true);
                                    keep = false;
                                }
                                ui.add_space(8.0);
                                if ghost_button_auto(ui, "No", TEXT_SECONDARY).clicked() {
                                    verdict = Some(false);
                                    keep = false;
                                }
                            });
                        });
                        if mr.should_close() {
                            keep = false;
                        }
                        match verdict {
                            Some(yes) => {
                                // R4-F6: the writes must mirror the labels
                                // exactly — a consent dialog's checkbox is
                                // the ONLY thing that widens the answer's
                                // scope beyond the asked lane.
                                match &lane {
                                    CodexLane::Ssh { host } => {
                                        self.prefs.codex_hook_hosts.insert(host.clone(), yes);
                                        if pending.always {
                                            self.prefs.codex_hook_all = Some(yes);
                                        }
                                    }
                                    CodexLane::LocalWindows => {
                                        self.prefs.codex_hook_local = Some(yes);
                                        // "Use this answer for WSL distros too"
                                        if pending.always {
                                            self.prefs.codex_hook_wsl = Some(yes);
                                        }
                                    }
                                    CodexLane::LocalWsl { distro } => {
                                        self.prefs
                                            .codex_hook_wsl_distros
                                            .insert(distro.clone(), yes);
                                        // "Use this answer for every WSL distro"
                                        if pending.always {
                                            self.prefs.codex_hook_wsl = Some(yes);
                                        }
                                    }
                                }
                                self.save_prefs();
                                if yes {
                                    self.start_codex_hook_install(ctx, terminal, lane);
                                } else {
                                    self.codex_hook_dismissed.insert(key);
                                }
                            }
                            None if keep => {
                                self.pending_codex_hook = Some(pending);
                            }
                            None => {
                                self.codex_hook_dismissed.insert(key);
                            }
                        }
                    }
                    None => {
                        keep = false;
                    }
                }
            }
        }

        for a in actions {
            // C2: sleep verbs get the freeze-geometry pre-pass — a collapsed
            // strip (rows reclaimed under a TUI) resizes back FIRST so the
            // daemon's freeze-frame capture matches the asleep/wake
            // presentation (the asleep lane holds the strip visible).
            match &a {
                C2D::SleepTerminal { id } => self.prepare_sleep_geometry(*id),
                C2D::SleepFolder { folder } => {
                    self.prepare_sleep_geometry_folder(*folder)
                }
                // R15-E (Astra 13): this window no longer wants the
                // terminal it deletes (a Reset of it changes nothing here).
                C2D::DeleteTerminal { id } => {
                    self.deleting.insert(*id);
                }
                _ => {}
            }
            self.send(a);
        }
        if keep {
            self.modal = Some(modal);
        } else {
            // Closed: re-arm the fade now. A consent scan in the next
            // frame's logic() can queue the next dialog before this
            // function ever sees a modal-less frame — it popped in at full
            // opacity.
            ctx.animate_bool_with_time(Id::new("tc-dialog-fade"), false, 0.0);
            // Typing resumes in the armed composer without a click (unless
            // an action just opened the next dialog).
            if self.modal.is_none() {
                self.refocus_composer();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(ctx: &egui::Context, checked: &mut bool, click_at: Option<Pos2>) -> Rect {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
        let mut events = Vec::new();
        if let Some(p) = click_at {
            events.push(egui::Event::PointerMoved(p));
            for pressed in [true, false] {
                events.push(egui::Event::PointerButton {
                    pos: p,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                });
            }
        }
        let raw = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
        let mut rect = Rect::NOTHING;
        let _ = ctx.run_ui(raw, |ui| rect = dialog_checkbox(ui, checked, "Don't warn again").rect);
        rect
    }

    /// The dialog field takes the keyboard on its own, and its Enter submits
    /// (through the field's lost_focus, not a global key read).
    #[test]
    fn dialog_input_enter_submits() {
        let ctx = egui::Context::default();
        let mut name = String::new();
        let run = |name: &mut String, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0))),
                events,
                ..Default::default()
            };
            let mut enter = false;
            let _ = ctx.run_ui(raw, |ui| enter = dialog_input(ui, name, "Folder name"));
            enter
        };
        assert!(!run(&mut name, vec![]));
        assert!(!run(&mut name, vec![egui::Event::Text("Work".into())]));
        assert_eq!(name, "Work", "the field had the keyboard without a click");
        let enter = egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        assert!(run(&mut name, vec![enter]));
    }

    /// The painted dialog checkbox behaves like one: a click anywhere on
    /// the row (box or label) toggles it — the row is one target.
    #[test]
    fn dialog_checkbox_toggles_on_box_and_label() {
        let ctx = egui::Context::default();
        let mut on = false;
        let r = frame(&ctx, &mut on, None);
        assert!(r.width() > 100.0, "box + label are one row: {r:?}");
        frame(&ctx, &mut on, Some(Pos2::new(r.min.x + 8.0, r.center().y)));
        assert!(on, "a click on the box checks it");
        frame(&ctx, &mut on, None);
        frame(&ctx, &mut on, Some(Pos2::new(r.max.x - 6.0, r.center().y)));
        assert!(!on, "a click on the label unchecks it");
    }
}
