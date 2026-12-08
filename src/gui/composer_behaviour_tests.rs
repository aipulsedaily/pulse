//! Composer behaviour (polish-02): keys, editing, recall, paste and submit
//! edge cases, driven through the real `show()` frame by frame. Every test
//! here asserts where the user's input ENDS UP — the draft, the PTY bytes,
//! or nowhere — because that is the composer's safety contract.

use super::*;
use crate::gui::term_backend::GridSize;

/// A backend parked at a clean captured prompt end.
fn backend_at_clean_prompt() -> TermBackend {
    let mut b = TermBackend::new(GridSize::default());
    b.set_stream_pos(0);
    b.enable_block_scan();
    let hex: String = r#"{"e":0,"n":1,"d":"C:"}"#
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut data = format!("\x1b]7717;0;pre;{hex}\x07").into_bytes();
    data.extend_from_slice(b"PS C:\\> ");
    data.extend_from_slice(b"\x1b]133;B\x07");
    b.advance_live(&data);
    assert!(b.cursor_at_prompt_end());
    b
}

fn rec(cmd: &str) -> BlockRec {
    BlockRec {
        epoch: 1,
        n: 0,
        cmd: cmd.into(),
        cwd: None,
        exit: Some(0),
        started_ms: 0,
        ended_ms: Some(1),
        start_off: 0,
        end_off: Some(1),
        truncated: false,
        shell: 0,
    }
}

/// One armed composer over a clean prompt, plus the egui context its
/// TextEdit state lives in.
struct Rig {
    ctx: egui::Context,
    b: TermBackend,
    recs: Vec<BlockRec>,
    st: ComposerState,
    cwd: Option<String>,
    /// The caller's overlay flag (history panel, launcher, rename…).
    overlay: bool,
    /// Show an egui Modal (Settings' kind) above the strip each frame.
    modal: bool,
}

impl Rig {
    fn new(history: &[&str]) -> Self {
        Self::with_cwd(history, None)
    }

    fn with_cwd(history: &[&str], cwd: Option<String>) -> Self {
        let b = backend_at_clean_prompt();
        let mut st = ComposerState::default();
        let now = Instant::now();
        st.on_stream_events(b.hook_counters(), now);
        let recs: Vec<BlockRec> = history.iter().map(|c| rec(c)).collect();
        st.tick(&b, &recs, true, true, false, now);
        assert_eq!(st.mode, ComposerMode::Compose);
        let mut rig = Rig {
            ctx: egui::Context::default(),
            b,
            recs,
            st,
            cwd,
            overlay: false,
            modal: false,
        };
        // The armed editor takes focus on the first frame.
        let o = rig.frame(vec![]);
        assert!(o.has_focus, "rig: editor focused");
        rig
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> ComposerOutput {
        self.frame_mods(events, Modifiers::NONE)
    }

    /// A frame whose held-modifier state is `mods` (what a Copy/Cut/Paste
    /// synthesized from a chord is judged by).
    fn frame_mods(&mut self, events: Vec<egui::Event>, mods: Modifiers) -> ComposerOutput {
        let strip = Rect::from_min_max(Pos2::new(0.0, 564.0), Pos2::new(800.0, 600.0));
        let grid = Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 564.0));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 600.0))),
            events,
            modifiers: mods,
            ..Default::default()
        };
        let (st, b, recs, cwd) = (&mut self.st, &self.b, &self.recs, self.cwd.as_deref());
        let (overlay, modal) = (self.overlay, self.modal);
        let mut out = None;
        let _ = self.ctx.run_ui(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                out = Some(show(
                    ui,
                    strip,
                    grid,
                    Uuid::nil(),
                    st,
                    b,
                    recs,
                    1,
                    true,
                    false,
                    overlay,
                    FontId::monospace(13.0),
                    None,
                    cwd,
                    None,
                ));
            });
            if modal {
                egui::Modal::new(Id::new("rig-modal")).show(ctx, |ui| {
                    ui.label("settings");
                });
            }
        });
        let o = out.expect("show ran");
        self.st.has_focus = o.has_focus; // the app's per-frame sync
        o
    }

    fn typed(&mut self, s: &str) {
        let o = self.frame(vec![egui::Event::Text(s.into())]);
        assert!(o.write.is_empty(), "typing never writes to the PTY");
    }

    fn press(&mut self, k: Key, m: Modifiers) -> ComposerOutput {
        self.frame(vec![key(k, m)])
    }

    /// The editor caret, in chars.
    fn caret(&self) -> usize {
        egui::text_edit::TextEditState::load(&self.ctx, Id::new(("composer", Uuid::nil())))
            .and_then(|s| s.cursor.char_range())
            .map(|r| r.primary.index.0)
            .expect("edit state exists")
    }
}

fn key(k: Key, m: Modifiers) -> egui::Event {
    egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: m,
    }
}

/// Winit on Windows stamps ctrl AND command for a Ctrl chord.
const CTRL: Modifiers = Modifiers {
    alt: false,
    ctrl: true,
    shift: false,
    mac_cmd: false,
    command: true,
};

// ── Enter ────────────────────────────────────────────────────────────────

/// The hint slot says "Shift+Enter — new line"; it used to SUBMIT (egui
/// matches `Modifiers::NONE` logically, so the submit consumer took the
/// shifted press too). Now it breaks the line at the caret, nothing
/// reaches the PTY, and the next plain Enter runs both lines as two
/// commands (the fusion-proof encoding: one `\r` per line).
#[test]
fn shift_enter_breaks_the_line_and_never_submits() {
    let mut r = Rig::new(&[]);
    r.typed("echo a");
    let o = r.press(Key::Enter, Modifiers::SHIFT);
    assert!(o.write.is_empty(), "Shift+Enter must never submit");
    assert!(!o.spacer_gesture);
    assert!(!r.st.buffering(), "nothing was submitted or queued");
    assert_eq!(r.st.draft, "echo a\n");
    r.typed("echo b");
    assert_eq!(r.st.draft, "echo a\necho b");
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert_eq!(o.write, b"echo a\recho b\r".to_vec());
    assert_eq!(r.st.draft, "");
}

/// Shift+Enter mid-draft splits at the caret (the TextEdit's own insert).
#[test]
fn shift_enter_splits_at_the_caret() {
    let mut r = Rig::new(&[]);
    r.typed("ab");
    r.press(Key::ArrowLeft, Modifiers::NONE);
    let o = r.press(Key::Enter, Modifiers::SHIFT);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "a\nb");
}

/// On an EMPTY draft Shift+Enter has nothing to separate: swallowed — no
/// newline grows the editor, no spacer, no bytes.
#[test]
fn shift_enter_on_an_empty_draft_is_swallowed() {
    let mut r = Rig::new(&[]);
    let o = r.press(Key::Enter, Modifiers::SHIFT);
    assert!(o.write.is_empty());
    assert!(!o.spacer_gesture);
    assert_eq!(r.st.draft, "");
    assert!(r.st.pending.is_empty(), "no spacer queued");
}

/// Unchanged contracts: plain Enter submits; Alt+Enter submits as it always
/// has; Ctrl+Enter stays inert (neither submits nor edits).
#[test]
fn plain_and_alt_enter_still_submit_ctrl_enter_inert() {
    let mut r = Rig::new(&[]);
    r.typed("ls");
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert_eq!(o.write, b"ls\r".to_vec());

    let mut r = Rig::new(&[]);
    r.typed("ls");
    let o = r.press(Key::Enter, Modifiers::ALT);
    assert_eq!(o.write, b"ls\r".to_vec());

    let mut r = Rig::new(&[]);
    r.typed("ls");
    let o = r.press(Key::Enter, CTRL);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "ls");
}

/// A key-repeat burst mixing both chords in one frame: the Shift presses
/// stay line breaks, the plain press submits — never the other way round.
#[test]
fn mixed_enter_burst_routes_each_press_by_its_modifiers() {
    let mut r = Rig::new(&[]);
    r.typed("x");
    let o = r.frame(vec![key(Key::Enter, Modifiers::SHIFT)]);
    assert!(o.write.is_empty());
    r.typed("y");
    let o = r.frame(vec![key(Key::Enter, Modifiers::NONE)]);
    assert_eq!(o.write, b"x\ry\r".to_vec(), "both lines, one \\r each");
}

/// Enter on a whitespace-only draft is the spacer gesture AND spends the
/// whitespace: it used to linger and prefix the next command with spaces.
#[test]
fn blank_enter_spends_a_whitespace_draft() {
    let mut r = Rig::new(&[]);
    r.typed("   ");
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert!(o.spacer_gesture || !r.st.pending.is_empty(), "the spacer gesture ran");
    assert_eq!(r.st.draft, "", "whitespace spent");
    r.typed("ls");
    assert_eq!(r.st.draft, "ls", "no stray leading spaces");
}

// ── History recall ───────────────────────────────────────────────────────

/// ArrowUp lands the caret at the END of the recalled command. It used to
/// keep its old char index, so `ab` + ↑ + `X` produced `caXrgo build …`.
#[test]
fn recall_lands_the_caret_at_the_end() {
    let mut r = Rig::new(&["cargo build --release"]);
    r.typed("ab");
    r.press(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(r.st.draft, "cargo build --release");
    assert_eq!(r.caret(), "cargo build --release".chars().count());
    r.typed("X");
    assert_eq!(r.st.draft, "cargo build --releaseX");
}

/// ArrowDown past the newest entry restores the stashed draft, caret at
/// its end too.
#[test]
fn recall_restore_lands_the_caret_at_the_end() {
    let mut r = Rig::new(&["git status"]);
    r.typed("half");
    r.press(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(r.st.draft, "git status");
    r.press(Key::ArrowDown, Modifiers::NONE);
    assert_eq!(r.st.draft, "half", "the typed draft is never lost");
    assert_eq!(r.caret(), 4);
    r.typed("!");
    assert_eq!(r.st.draft, "half!");
}

/// Shift+Up / Shift+Down are the editor's selection gestures, never a
/// history walk.
#[test]
fn shift_arrows_never_walk_history() {
    let mut r = Rig::new(&["git status"]);
    r.typed("draft");
    r.press(Key::ArrowUp, Modifiers::SHIFT);
    assert_eq!(r.st.draft, "draft");
    assert!(r.st.recall.is_none());
    r.press(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(r.st.draft, "git status");
    r.press(Key::ArrowDown, Modifiers::SHIFT);
    assert_eq!(r.st.draft, "git status", "Shift+Down does not restore");
    r.press(Key::ArrowDown, Modifiers::NONE);
    assert_eq!(r.st.draft, "draft");
}

// ── Ctrl+C at a prompt ───────────────────────────────────────────────────

/// Ctrl+C with nothing selected at a prompt abandons the line (shell
/// parity). NOTHING reaches the PTY — no `^C` at a prompt — and Ctrl+Z
/// brings the text straight back.
#[test]
fn ctrl_c_at_prompt_cancels_the_line_and_ctrl_z_restores_it() {
    let mut r = Rig::new(&[]);
    r.typed("git sta");
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(o.write.is_empty(), "a prompt-side Ctrl+C never ships ^C");
    assert_eq!(r.st.draft, "");
    assert!(r.st.pending.is_empty() && !r.st.buffering());
    assert_eq!(r.st.mode, ComposerMode::Compose, "the editor stays armed");
    let o = r.press(Key::Z, CTRL);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "git sta", "Ctrl+Z restores the abandoned line");
}

/// Inside the post-submit window a Ctrl+C is aimed at the command just
/// submitted, never at the next line being typed: the typeahead draft
/// survives it.
#[test]
fn ctrl_c_right_after_submit_never_clears_the_typeahead_draft() {
    let mut r = Rig::new(&[]);
    r.typed("sleep 10");
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert_eq!(o.write, b"sleep 10\r".to_vec());
    assert!(r.st.buffering(), "post-submit window open");
    r.typed("next");
    r.frame(vec![egui::Event::Copy]);
    assert_eq!(r.st.draft, "next", "typeahead draft kept");
}

/// Ctrl+C also ends a recall walk and a Tab cycle: nothing stale can
/// resurrect into the next line.
#[test]
fn ctrl_c_clears_recall_state() {
    let mut r = Rig::new(&["git status"]);
    r.typed("half");
    r.press(Key::ArrowUp, Modifiers::NONE);
    assert!(r.st.recall.is_some());
    r.frame(vec![egui::Event::Copy]);
    assert_eq!(r.st.draft, "");
    assert!(r.st.recall.is_none());
    assert!(r.st.tab.is_none() && r.st.tab_wait.is_none());
}

/// With an editor selection Ctrl+C is a plain copy: the draft is untouched.
#[test]
fn ctrl_c_with_an_editor_selection_copies_and_keeps_the_draft() {
    let mut r = Rig::new(&[]);
    r.typed("echo hi");
    r.press(Key::A, CTRL); // select all
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "echo hi");
}

/// Ctrl+C on an empty draft at a prompt: nothing at all happens.
#[test]
fn ctrl_c_on_an_empty_draft_is_inert() {
    let mut r = Rig::new(&[]);
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "");
    assert_eq!(r.st.mode, ComposerMode::Compose);
}

/// While the Ctrl-R overlay is open Ctrl+C is the query box's own copy —
/// it neither cancels the search nor touches the stash.
#[test]
fn ctrl_c_inside_search_leaves_query_and_stash_alone() {
    let mut r = Rig::new(&["git status"]);
    r.typed("kept");
    r.press(Key::R, CTRL);
    assert!(r.st.search_active());
    r.typed("git");
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(o.write.is_empty());
    assert!(r.st.search_active());
    assert_eq!(r.st.draft, "git");
    assert_eq!(r.st.search.as_ref().unwrap().saved, "kept");
}

// ── History ghost ────────────────────────────────────────────────────────

/// Ctrl+Right at the end accepts the ghost one WORD at a time; plain
/// Right still takes the rest.
#[test]
fn ctrl_right_accepts_the_next_ghost_word() {
    let mut r = Rig::new(&["git commit -m wip"]);
    r.typed("git");
    r.press(Key::ArrowRight, CTRL);
    assert_eq!(r.st.draft, "git commit");
    assert_eq!(r.caret(), 10);
    r.press(Key::ArrowRight, CTRL);
    assert_eq!(r.st.draft, "git commit -m");
    r.press(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(r.st.draft, "git commit -m wip");
}

/// Ctrl+Right mid-draft (or with no ghost) is ordinary word motion: the
/// draft is never edited.
#[test]
fn ctrl_right_mid_draft_is_only_motion() {
    let mut r = Rig::new(&["git commit -m wip"]);
    r.typed("git");
    r.press(Key::Home, Modifiers::NONE);
    r.press(Key::ArrowRight, CTRL);
    assert_eq!(r.st.draft, "git");
}

/// Right over a selection collapses it (the TextEdit's gesture) instead of
/// splicing the suggestion in; Shift+Right never accepts either.
#[test]
fn right_over_a_selection_or_with_shift_never_accepts_the_ghost() {
    let mut r = Rig::new(&["git commit -m wip"]);
    r.typed("git");
    r.press(Key::A, CTRL);
    r.press(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(r.st.draft, "git", "Right collapsed the selection only");
    r.press(Key::ArrowRight, Modifiers::SHIFT);
    assert_eq!(r.st.draft, "git", "Shift+Right is selection");
    r.press(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(r.st.draft, "git commit -m wip");
}

/// Accepting the ghost is one undo step back to exactly what was typed.
#[test]
fn ghost_accept_is_one_undo_step() {
    let mut r = Rig::new(&["git commit -m wip"]);
    r.typed("git");
    r.press(Key::ArrowRight, Modifiers::NONE);
    assert_eq!(r.st.draft, "git commit -m wip");
    r.press(Key::Z, CTRL);
    assert_eq!(r.st.draft, "git");
}

#[test]
fn ghost_next_word_table() {
    assert_eq!(ghost_next_word(" commit -m x"), " commit");
    assert_eq!(ghost_next_word("mit -m x"), "mit");
    assert_eq!(ghost_next_word("sers\\proj"), "sers\\proj");
    assert_eq!(ghost_next_word("   "), "   ");
    assert_eq!(ghost_next_word("  é ü"), "  é");
    assert_eq!(ghost_next_word(""), "");
}

// ── Tab completion undo ──────────────────────────────────────────────────

/// A fresh completion is one undo step: Ctrl+Z returns the typed token
/// even when the Tab came within egui's one-second undo settle.
#[test]
fn fresh_tab_completion_is_one_undo_step() {
    let dir = std::env::temp_dir().join(format!(
        "tc_comp_p02_{}_{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(dir.join("alpha")).unwrap();
    let mut r = Rig::with_cwd(&[], Some(dir.to_str().unwrap().to_owned()));
    r.typed("cd al");
    r.press(Key::Tab, Modifiers::NONE);
    assert_eq!(r.st.draft, "cd alpha\\");
    r.press(Key::Z, CTRL);
    assert_eq!(r.st.draft, "cd al");
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Submission encoding ──────────────────────────────────────────────────

/// A TAB headed for an un-bracketed line editor is a completion keystroke;
/// it becomes a space there. Bracketed shells keep it literally.
#[test]
fn unbracketed_submission_never_carries_a_tab_keystroke() {
    let plain = TermBackend::new(GridSize::default());
    assert_eq!(submission_bytes(&plain, "echo a\tb"), b"echo a b\r".to_vec());
    assert_eq!(
        submission_bytes(&plain, "a\tb\nc\td"),
        b"a b\rc d\r".to_vec(),
        "every line of a multi-line draft"
    );
    let mut bracketed = TermBackend::new(GridSize::default());
    bracketed.advance(b"\x1b[?2004h");
    assert_eq!(
        submission_bytes(&bracketed, "echo a\tb"),
        b"\x1b[200~echo a\tb\x1b[201~\r".to_vec()
    );
    // No tab: untouched (borrowed).
    assert!(matches!(
        unbracketed_text("ls", false),
        std::borrow::Cow::Borrowed("ls")
    ));
}

/// The cmd ledger lane (the daemon types the line itself) obeys the same
/// rule: cmd.exe never brackets.
#[test]
fn cmd_ledger_submission_never_carries_a_tab_keystroke() {
    let b = TermBackend::new(GridSize::default());
    let mut st = ComposerState {
        is_cmd: true,
        draft: "dir\t/b".into(),
        ..Default::default()
    };
    let (bytes, spacer) = st.submit(&b, None, None);
    assert!(bytes.is_empty() && !spacer, "the ledger lane writes, not us");
    assert_eq!(st.take_submit_cmd().as_deref(), Some("dir /b"));
}

// ── Neon-audit adoptions (polish-02) ─────────────────────────────────────

const CTRL_SHIFT: Modifiers = Modifiers {
    alt: false,
    ctrl: true,
    shift: true,
    mac_cmd: false,
    command: true,
};

/// AltGr (Windows: Ctrl+Alt) + C/X/V arrive as synthesized Copy/Cut/Paste
/// on layouts where they compose a character. In the editor they must do
/// nothing at all: no line cancel, no cut, no clipboard paste.
#[test]
fn altgr_synthesized_clipboard_events_are_inert() {
    let altgr = Modifiers {
        alt: true,
        ctrl: true,
        shift: false,
        mac_cmd: false,
        command: true,
    };
    let mut r = Rig::new(&[]);
    r.typed("echo hi");
    let o = r.frame_mods(vec![egui::Event::Copy], altgr);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "echo hi", "AltGr+C never cancels the line");
    r.press(Key::A, CTRL);
    r.frame_mods(vec![egui::Event::Cut], altgr);
    assert_eq!(r.st.draft, "echo hi", "AltGr+X never cuts");
    r.press(Key::End, Modifiers::NONE);
    r.frame_mods(vec![egui::Event::Paste("CLIP".into())], altgr);
    assert_eq!(r.st.draft, "echo hi", "AltGr+V never pastes");
    // The real chords still work.
    r.frame(vec![egui::Event::Paste("!".into())]);
    assert_eq!(r.st.draft, "echo hi!");
}

/// With an overlay owning the keyboard the composer keeps its hands off
/// Copy: no line cancel (and, busy, no interrupt) for a copy aimed at the
/// overlay's own field.
#[test]
fn overlay_open_leaves_copy_to_the_overlay() {
    let mut r = Rig::new(&[]);
    r.typed("echo hi");
    r.overlay = true;
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "echo hi");
}

/// An egui Modal above the strip (Settings) counts as an overlay even
/// though the caller's flag doesn't list it: Enter, Tab and Ctrl+C belong
/// to the modal.
#[test]
fn an_egui_modal_above_the_strip_owns_the_keyboard() {
    let mut r = Rig::new(&[]);
    r.typed("echo hi");
    r.modal = true;
    r.frame(vec![]); // the modal layer registers
    r.frame(vec![]);
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert!(o.write.is_empty(), "Enter in Settings never runs the draft");
    r.frame(vec![egui::Event::Copy]);
    r.press(Key::Tab, Modifiers::NONE);
    assert_eq!(r.st.draft, "echo hi");
    // Modal gone: the editor works again.
    r.modal = false;
    r.frame(vec![]);
    r.frame(vec![]);
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert_eq!(o.write, b"echo hi\r".to_vec());
}

/// A full Blocks resync can shrink `recs` under a live walk: no panic, and
/// the walk continues from what exists.
#[test]
fn recall_survives_recs_shrinking_mid_walk() {
    let mut st = ComposerState {
        draft: "old".into(),
        recall: Some((RecallSrc::Recs(7), "typed".into())),
        ..Default::default()
    };
    let recs = vec![rec("a"), rec("b")];
    st.recall_prev(&recs);
    assert_eq!(st.draft, "b");
    st.recall_next(&recs);
    assert_eq!(st.draft, "typed", "past newest restores the typed draft");
}

/// Submitting / recalling / inserting a line drops a Tab cycle computed
/// against the old line, so `Tab` and `Esc` can't act on stale candidates.
#[test]
fn line_changes_drop_stale_tab_state() {
    let dir = std::env::temp_dir().join(format!(
        "tc_comp_p02b_{}_{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(dir.join("alpha")).unwrap();
    std::fs::create_dir_all(dir.join("bravo")).unwrap();
    let cwd = dir.to_str().unwrap();
    let b = TermBackend::new(GridSize::default());
    let mut st = ComposerState {
        draft: "cd ".into(),
        ..Default::default()
    };
    st.tab_press(Some(cwd), 3, 1, None).unwrap();
    assert!(st.tab_active());
    let shown = st.draft.clone();
    let _ = st.submit(&b, None, None);
    assert!(st.tab.is_none(), "submit drops the cycle");
    // The same text coming back (recall) must not re-attach the cycle.
    st.draft = shown.clone();
    st.tab_press(Some(cwd), 3, 1, None).unwrap();
    st.recall_prev(&[rec(&shown)]);
    assert!(!st.tab_active(), "recall drops the cycle");
    st.tab_press(Some(cwd), 3, 1, None);
    st.insert_history("ls");
    assert!(st.tab.is_none(), "insert drops the cycle");
    let _ = std::fs::remove_dir_all(&dir);
}

/// insert_history over an EMPTY draft leaves no stale stash behind.
#[test]
fn insert_over_empty_draft_clears_a_stale_stash() {
    let mut st = ComposerState {
        recall: Some((RecallSrc::History, "unrelated".into())),
        ..Default::default()
    };
    st.insert_history("ls");
    assert!(st.recall.is_none());
    st.recall_next(&[]);
    assert_eq!(st.draft, "ls", "ArrowDown restores nothing unrelated");
}

/// A drop / middle-click paste over an open Ctrl-R overlay lands in the
/// REAL draft (overlay closed), never in the query an Esc would discard.
#[test]
fn dropped_text_over_search_joins_the_real_draft() {
    let mut st = ComposerState {
        mode: ComposerMode::Compose,
        draft: "cat".into(),
        ..Default::default()
    };
    st.search_begin();
    st.draft = "qry".into();
    st.insert_dropped_text("'C:\\f.txt'");
    assert!(!st.search_active());
    assert_eq!(st.draft, "cat 'C:\\f.txt'");
}

/// r2-09 (integrated): only exactly Ctrl+R opens the history search —
/// Ctrl+Shift+R (whose job is walking back once it is open) and Ctrl+Alt+R
/// (AltGr+R on many layouts) do not.
#[test]
fn only_exactly_ctrl_r_opens_the_search() {
    let mut r = Rig::new(&["git a", "git b"]);
    r.press(Key::R, CTRL_SHIFT);
    assert!(!r.st.search_active(), "Ctrl+Shift+R");
    r.press(Key::R, CTRL | Modifiers::ALT);
    assert!(!r.st.search_active(), "Ctrl+Alt+R");
    r.press(Key::R, CTRL);
    assert!(r.st.search_active(), "Ctrl+R");
}

/// Ctrl+Shift+R walks the results backwards (wrapping); Ctrl+G aborts and
/// restores the stash; a multi-line paste into the query is flattened.
#[test]
fn search_reverse_cycle_abort_and_flat_paste() {
    let mut r = Rig::new(&["git a", "git b", "git c"]);
    r.typed("kept");
    r.press(Key::R, CTRL);
    assert!(r.st.search_active());
    r.press(Key::R, CTRL_SHIFT);
    assert_eq!(r.st.search.as_ref().unwrap().sel, 2, "reverse wraps to the end");
    r.press(Key::R, CTRL);
    assert_eq!(r.st.search.as_ref().unwrap().sel, 0, "forward wraps back");
    r.frame(vec![egui::Event::Paste("git\nb\n".into())]);
    assert_eq!(r.st.draft, "git b", "query stays one line");
    let o = r.press(Key::G, CTRL);
    assert!(o.write.is_empty());
    assert!(!r.st.search_active(), "Ctrl+G aborts");
    assert_eq!(r.st.draft, "kept");
    assert_eq!(r.st.mode, ComposerMode::Compose);
}

/// Opening/closing the overlay resets the editor's undo history: Ctrl+Z
/// after Esc never turns the restored draft back into the old query.
#[test]
fn search_and_draft_never_share_undo_history() {
    let mut r = Rig::new(&["git status"]);
    r.typed("cargo");
    r.press(Key::R, CTRL);
    r.typed("git");
    r.press(Key::Escape, Modifiers::NONE);
    assert_eq!(r.st.draft, "cargo");
    r.press(Key::Z, CTRL);
    assert_eq!(r.st.draft, "cargo", "no query resurrected by undo");
    // And inside the query Ctrl+Z never digs up the stashed draft.
    r.press(Key::R, CTRL);
    r.press(Key::Z, CTRL);
    assert_eq!(r.st.draft, "", "query undo stays inside the query");
    assert_eq!(r.st.search.as_ref().unwrap().saved, "cargo");
}

#[test]
fn draft_is_multiline_ignores_trailing_breaks() {
    assert!(!draft_is_multiline(""));
    assert!(!draft_is_multiline("dir"));
    assert!(!draft_is_multiline("dir\n"));
    assert!(!draft_is_multiline("dir\n\n"));
    assert!(draft_is_multiline("dir\ncls"));
    assert!(draft_is_multiline("dir\ncls\n"));
}

/// On cmd a trailing break no longer refuses a one-line command (the
/// ledger gets it trimmed), and Enter on a REAL multi-line draft is
/// swallowed instead of stacking more blank lines.
#[test]
fn cmd_one_line_rules() {
    let b = TermBackend::new(GridSize::default());
    let mut st = ComposerState {
        is_cmd: true,
        draft: "dir\n".into(),
        ..Default::default()
    };
    let _ = st.submit(&b, None, None);
    assert_eq!(st.take_submit_cmd().as_deref(), Some("dir"));
    assert_eq!(st.draft, "");

    let mut r = Rig::new(&[]);
    r.st.is_cmd = true;
    r.typed("dir");
    r.press(Key::Enter, Modifiers::SHIFT);
    r.typed("cls");
    assert_eq!(r.st.draft, "dir\ncls");
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert!(o.write.is_empty());
    assert!(r.st.take_submit_cmd().is_none());
    assert_eq!(r.st.draft, "dir\ncls", "Enter swallowed, no blank line added");
}

/// Esc during an ArrowUp walk restores the line being typed and stays in
/// the editor; the next Esc blurs as always.
#[test]
fn esc_reverts_a_recall_walk_then_blurs() {
    let mut r = Rig::new(&["git status", "cargo build"]);
    r.typed("half");
    r.press(Key::ArrowUp, Modifiers::NONE);
    r.press(Key::ArrowUp, Modifiers::NONE);
    assert_eq!(r.st.draft, "git status");
    r.press(Key::Escape, Modifiers::NONE);
    assert_eq!(r.st.draft, "half");
    assert!(r.st.recall.is_none());
    assert_eq!(r.st.mode, ComposerMode::Compose, "first Esc only reverts");
    assert_eq!(r.caret(), 4);
    r.press(Key::Escape, Modifiers::NONE);
    assert_eq!(r.st.mode, ComposerMode::Raw(RawReason::UserRaw));
    assert_eq!(r.st.draft, "half", "blur keeps the draft");
}

/// The shell line-editing chords come from egui's TextEdit natively —
/// pinned so a future key consumer can't silently steal them.
#[test]
fn shell_kill_chords_work_in_the_editor() {
    let mut r = Rig::new(&[]);
    r.typed("git commit message");
    r.press(Key::W, CTRL);
    assert_eq!(r.st.draft, "git commit ");
    r.press(Key::Backspace, CTRL);
    assert_eq!(r.st.draft, "git ");
    r.press(Key::Home, Modifiers::NONE);
    r.press(Key::K, CTRL);
    assert_eq!(r.st.draft, "");
    r.typed("abc def");
    r.press(Key::U, CTRL);
    assert_eq!(r.st.draft, "");
}

/// Neon #15 (via polish-03): leading query whitespace is ignored, entries
/// dedupe on trimmed text, and a trailing query space still narrows.
#[test]
fn search_query_trim_and_trimmed_dedupe() {
    let recs: Vec<BlockRec> = ["git status", "ls ", "ls", "git stash"].iter().map(|c| rec(c)).collect();
    let cmds = |q: &str| -> Vec<String> {
        search_results(&recs, q, SEARCH_MAX).into_iter().map(|h| h.cmd).collect()
    };
    assert_eq!(cmds("  git"), cmds("git"), "leading spaces ignored");
    assert_eq!(cmds("   "), cmds(""), "an all-space query is the recency list");
    let all = cmds("");
    assert_eq!(all, vec!["git stash", "ls", "git status"], "`ls`/`ls ` are one row, newest spelling");
    assert_eq!(cmds("git stat"), vec!["git status"]);
}

/// The memo returns the very same result while nothing changed, and
/// recomputes the moment the query or the history does.
#[test]
fn search_results_cache_hits_and_invalidates() {
    let ctx = egui::Context::default();
    let id = Id::new("p02-cache");
    let mut recs: Vec<BlockRec> = ["git a", "git b"].iter().map(|c| rec(c)).collect();
    let a = search_results_cached(&ctx, id, &recs, "git", SEARCH_MAX);
    let b = search_results_cached(&ctx, id, &recs, "git", SEARCH_MAX);
    assert!(std::sync::Arc::ptr_eq(&a, &b), "cache hit");
    let c = search_results_cached(&ctx, id, &recs, "git b", SEARCH_MAX);
    assert!(!std::sync::Arc::ptr_eq(&a, &c), "query change recomputes");
    assert_eq!(c[0].cmd, "git b");
    let mut newer = rec("git c");
    newer.n = 9;
    recs.push(newer);
    let d = search_results_cached(&ctx, id, &recs, "git", SEARCH_MAX);
    assert_eq!(d[0].cmd, "git c", "history change recomputes");
}

// ── r3-02: input honesty through the real show() ─────────────────────────

/// While the link to Pulse's background service is down nothing typed can
/// reach the terminal: Enter neither runs, queues nor clears the draft. It
/// used to "submit" into the void, and the command vanished from the
/// editor. When the link is back the same Enter runs it.
#[test]
fn enter_is_inert_while_the_link_is_down() {
    let mut r = Rig::new(&[]);
    r.typed("ls");
    r.st.link_down = true;
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert!(o.write.is_empty(), "nothing is sent");
    assert_eq!(r.st.draft, "ls", "the draft is kept exactly");
    assert!(!r.st.buffering(), "nothing was queued to fire on reconnect");
    r.st.link_down = false;
    let o = r.press(Key::Enter, Modifiers::NONE);
    assert!(!o.write.is_empty(), "the link is back: Enter runs it");
    assert_eq!(r.st.draft, "");
}

/// (Neon 02 #12) Ctrl+C a beat after Enter, before the exec hook lands, is
/// aimed at the command just submitted. It was swallowed by both Ctrl+C
/// arms. Now it interrupts, and a queued line folds into the draft instead
/// of being destroyed.
#[test]
fn ctrl_c_inside_the_window_interrupts_and_folds_the_queue() {
    let mut r = Rig::new(&[]);
    r.typed("sleep 10");
    r.press(Key::Enter, Modifiers::NONE);
    assert!(r.st.post_submit.is_some(), "premise: window open, no exec yet");
    r.typed("ls");
    r.press(Key::Enter, Modifiers::NONE);
    assert_eq!(r.st.queued_lines(), vec![(0, "ls")], "premise: queued");
    r.typed("next");
    let o = r.frame(vec![egui::Event::Copy]);
    assert!(!o.write.is_empty(), "the interrupt reached the command");
    assert!(r.st.pending.is_empty() && !r.st.buffering());
    assert_eq!(r.st.draft, "ls\nnext", "the queue folded, nothing lost");
}

/// Esc over a blank draft takes the newest queued line back into the editor
/// (the undo of the Enter that queued it), so it will not run on its own.
/// The next Esc blurs as always.
#[test]
fn esc_takes_the_newest_queued_line_back() {
    let mut r = Rig::new(&[]);
    // A command is running (its exec hook): the queue waits for its prompt.
    let hex: String = r#"{"c":"make"}"#.bytes().map(|b| format!("{b:02x}")).collect();
    r.b.advance_live(format!("make\x1b]7717;0;exec;{hex}\x07\r\n").as_bytes());
    r.st.on_stream_events(r.b.hook_counters(), Instant::now());
    r.st.draft = "cargo build".into();
    r.st.queue_draft_at(Instant::now());
    r.st.draft = "cargo test".into();
    r.st.queue_draft_at(Instant::now());
    let o = r.press(Key::Escape, Modifiers::NONE);
    assert!(o.write.is_empty());
    assert_eq!(r.st.draft, "cargo test", "the newest line is back in the editor");
    assert_eq!(r.st.queued_lines(), vec![(0, "cargo build")]);
    assert_eq!(r.st.mode, ComposerMode::Compose, "this Esc did not leave the editor");
    r.press(Key::Escape, Modifiers::NONE);
    assert_eq!(r.st.mode, ComposerMode::Raw(RawReason::UserRaw), "the next Esc blurs");
}
