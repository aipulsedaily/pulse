//! Composer INPUT HONESTY (r3-02): what the user typed goes where they meant
//! it to, and nothing runs that they did not see and confirm.
//!
//! - a queue never auto-fires once it is stale (a line queued a minute ago,
//!   or a prompt that came back while nobody watched): it folds into the
//!   visible draft;
//! - a password typed ahead after `sudo su⏎` reaches sudo, never the draft;
//! - keys typed between a question painting and the yield decision answer
//!   that question, instead of sitting stranded in the draft;
//! - the hidden-cursor yield has a release edge for programs that keep
//!   logging;
//! - a busy click hands the keyboard over only with evidence of a reader,
//!   and the handover is narrated either way.

use super::*;
use crate::gui::prompt_detect::{QUESTION_QUIET, SHAPE_QUIET};
use crate::gui::term_backend::GridSize;

/// Hex-encode a hook payload the way the bootstrap does (token "0").
fn hook(verb: &str, json: &str) -> Vec<u8> {
    let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7717;0;{verb};{hex}\x07").into_bytes()
}

/// A 60x8 terminal with a hooked prompt on the bottom row, cursor clean.
fn prompt_backend() -> TermBackend {
    let mut b = TermBackend::new(GridSize {
        cols: 60,
        rows: 8,
        cell_width: 8.0,
        cell_height: 16.0,
    });
    b.set_stream_pos(0);
    b.enable_block_scan();
    b.advance_live(b"l0\r\nl1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\n");
    let mut d = hook("pre", r#"{"e":0,"n":1,"d":"/home/u"}"#);
    d.extend_from_slice(b"u@box:~$ \x1b]133;B\x07");
    b.advance_live(&d);
    assert!(b.cursor_at_prompt_end());
    b
}

fn open(cmd: &str) -> BlockRec {
    BlockRec {
        epoch: 1,
        n: 0,
        cmd: cmd.into(),
        cwd: None,
        exit: None,
        started_ms: 0,
        ended_ms: None,
        start_off: 0,
        end_off: None,
        truncated: false,
        shell: 0,
    }
}

/// An armed composer over a clean hooked prompt.
fn armed() -> (TermBackend, ComposerState) {
    let b = prompt_backend();
    let mut st = ComposerState::default();
    let t = Instant::now();
    st.on_stream_events(b.hook_counters(), t);
    st.tick(&b, &[], true, true, false, t);
    assert_eq!(st.mode, ComposerMode::Compose, "armed at the clean prompt");
    st.has_focus = true;
    (b, st)
}

/// Submit `cmd` from the composer and let the shell exec it (exec hook +
/// the echo's line break). Returns the instant of the exec output.
fn run(st: &mut ComposerState, b: &mut TermBackend, cmd: &str) -> Instant {
    st.draft = cmd.into();
    let row = b.cursor_line();
    let _ = st.submit(b, Some(row), Some("~"));
    let mut d = cmd.as_bytes().to_vec();
    d.extend(hook("exec", &format!(r#"{{"c":"{cmd}"}}"#)));
    d.extend_from_slice(b"\r\n");
    b.advance_live(&d);
    let t = b.last_output_at().expect("live output stamps the clock");
    st.on_stream_events(b.hook_counters(), t);
    t
}

/// Output from the running program; returns the output's own instant (the
/// clock the detector's quiet windows run on).
fn out(st: &mut ComposerState, b: &mut TermBackend, bytes: &[u8]) -> Instant {
    b.advance_live(bytes);
    let t = b.last_output_at().expect("live output stamps the clock");
    st.on_stream_events(b.hook_counters(), t);
    t
}

/// The command's prompt comes back (pre + prompt + 133;B).
fn prompt_returns(st: &mut ComposerState, b: &mut TermBackend, at: Instant) {
    let mut d = b"\r\n".to_vec();
    d.extend(hook("pre", r#"{"e":0,"n":2,"d":"/home/u"}"#));
    d.extend_from_slice(b"u@box:~$ \x1b]133;B\x07");
    b.advance_live(&d);
    st.on_stream_events(b.hook_counters(), at);
}

/// `cmd` is running under a held busy Compose, its post-submit window
/// closed (the steady state of a long command). Returns the instant the
/// window closed.
fn busy(st: &mut ComposerState, b: &mut TermBackend, cmd: &str) -> (Vec<BlockRec>, Instant) {
    let t = run(st, b, cmd);
    let recs = vec![open(cmd)];
    st.tick(b, &recs, true, true, false, t);
    let t1 = t + POST_SUBMIT_FLUSH + Duration::from_millis(10);
    st.tick(b, &recs, true, true, false, t1);
    assert_eq!(st.mode, ComposerMode::Compose, "busy Compose holds");
    assert!(st.post_submit.is_none(), "window closed");
    (recs, t1)
}

fn sent(st: &mut ComposerState) -> String {
    String::from_utf8(st.take_pending_clear().unwrap_or_default()).unwrap()
}

// ── The stale queue ──────────────────────────────────────────────────────

/// THE 3 a.m. bug: a line queued under a long run used to fire whenever the
/// run ended, as root, hours later. A queue older than QUEUE_STALE folds
/// into the visible draft at its prompt instead, and nothing is written.
#[test]
fn a_stale_queue_folds_into_the_draft_instead_of_running() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "python3 bot.py");
    st.draft = "git pull".into();
    st.queue_draft_at(t1);
    let later = t1 + QUEUE_STALE + Duration::from_secs(1);
    prompt_returns(&mut st, &mut b, later);
    st.tick(&b, &recs, true, true, false, later);
    assert_eq!(st.mode, ComposerMode::Compose);
    let row = b.cursor_line();
    assert!(
        st.pump_pending(&b, Some(row), Some("~"), later).is_none(),
        "a stale line never fires on its own"
    );
    assert_eq!(st.draft, "git pull", "it waits, visible, for a deliberate Enter");
    assert!(st.pending.is_empty());
    assert_eq!(st.queue_stale_in(later), None, "nothing queued any more");
}

/// The same queue, still fresh at its prompt, fires exactly as before (the
/// type-ahead contract for an ordinary `cargo build` + `cargo test⏎`).
#[test]
fn a_fresh_queue_still_fires_at_its_prompt() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "cargo build");
    st.draft = "cargo test".into();
    st.queue_draft_at(t1);
    assert_eq!(st.queue_stale_in(t1), Some(QUEUE_STALE));
    let back = t1 + Duration::from_secs(20);
    assert_eq!(st.queue_stale_in(back), Some(QUEUE_STALE - Duration::from_secs(20)));
    prompt_returns(&mut st, &mut b, back);
    st.tick(&b, &recs, true, true, false, back);
    let row = b.cursor_line();
    let (bytes, spacer) = st
        .pump_pending(&b, Some(row), Some("~"), back)
        .expect("a fresh queue fires at its prompt");
    assert!(!spacer);
    assert!(String::from_utf8_lossy(&bytes).contains("cargo test"));
}

/// A prompt that came back while nobody watched (the tab was left, the
/// window minimised: no frame pumped the queue) is not the moment the user
/// queued for. Returning to the tab folds the queue; it never fires at a
/// prompt the user has not looked at yet.
#[test]
fn a_queue_never_fires_at_a_prompt_nobody_watched_come_back() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "make deploy");
    st.draft = "./restart.sh".into();
    st.queue_draft_at(t1);
    let back = t1 + Duration::from_secs(5);
    prompt_returns(&mut st, &mut b, back);
    // The user comes back to the tab 3s after the prompt did.
    let looked = back + QUEUE_PROMPT_STALE + Duration::from_secs(1);
    st.tick(&b, &recs, true, true, false, looked);
    let row = b.cursor_line();
    assert!(st.pump_pending(&b, Some(row), Some("~"), looked).is_none());
    assert_eq!(st.draft, "./restart.sh");
}

/// The queue API the lane paints: lines (not spacers) with their index, the
/// × removes one, and Esc's unqueue takes the newest back into the draft.
#[test]
fn queued_lines_unqueue_and_take_back() {
    let mut st = ComposerState::default();
    let t = Instant::now();
    for line in ["a", "", "b", ""] {
        st.draft = line.into();
        st.queue_draft_at(t);
    }
    assert_eq!(st.queued_lines(), vec![(0, "a"), (2, "b")]);
    st.unqueue(99); // a stale index is a no-op
    assert_eq!(st.queued_lines().len(), 2);
    st.unqueue(0);
    assert_eq!(st.queued_lines(), vec![(1, "b")]);
    st.unqueue_last_into_draft();
    assert_eq!(st.draft, "b", "the newest line is back in the editor");
    assert!(st.queued_lines().is_empty());
    assert_eq!(st.pending.len(), 1, "only the spacer queued before it remains");
}

/// While the link to the background service is down nothing pumps: the
/// queue waits (and the reconnect's Reset folds it).
#[test]
fn the_queue_waits_while_the_link_is_down() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "cargo build");
    st.draft = "cargo test".into();
    st.queue_draft_at(t1);
    let back = t1 + Duration::from_secs(1);
    prompt_returns(&mut st, &mut b, back);
    st.tick(&b, &recs, true, true, false, back);
    st.link_down = true;
    let row = b.cursor_line();
    assert!(st.pump_pending(&b, Some(row), Some("~"), back).is_none());
    assert_eq!(st.queued_lines(), vec![(0, "cargo test")], "kept, not fired, not folded");
    st.link_down = false;
    assert!(st.pump_pending(&b, Some(row), Some("~"), back).is_some());
}

// ── Type-ahead into a password prompt ────────────────────────────────────

/// `sudo su⏎`, the password and ⏎ typed before `[sudo] password for` paints
/// (ssh RTT plus PAM). It used to be queued as a COMMAND, then folded into
/// the VISIBLE draft at the password yield: plaintext on screen, sudo got
/// nothing, and Enter at the next prompt would have run it into history.
#[test]
fn a_password_typed_ahead_after_sudo_reaches_sudo() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "sudo su");
    st.draft = "hunter2".into();
    st.queue_draft_at(t1 + Duration::from_millis(200));
    out(&mut st, &mut b, b"[sudo] password for alice: ");
    st.tick(&b, &recs, true, true, false, t1 + Duration::from_millis(400));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "the keys are sudo's");
    assert_eq!(sent(&mut st), "hunter2\r", "the password reached sudo, with its Enter");
    assert_eq!(st.draft, "", "never in the visible draft");
    assert!(st.pending.is_empty());
}

/// The common race: the prompt paints mid-password. What was typed before
/// it goes to sudo too (the rest follows raw, through the grid).
#[test]
fn a_half_typed_password_goes_to_sudo_not_the_draft() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "sudo -i");
    st.draft = "hun".into();
    out(&mut st, &mut b, b"[sudo] password for alice: ");
    st.tick(&b, &recs, true, true, false, t1 + Duration::from_millis(100));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "hun");
    assert_eq!(st.draft, "");
}

/// Past SECRET_TYPEAHEAD the line was typed for the shell, long after the
/// submission: it folds into the draft as before (where it was already
/// visible while typed) and nothing is sent to the password prompt.
#[test]
fn a_late_password_prompt_takes_no_type_ahead() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "./deploy.sh");
    let late = t1 + SECRET_TYPEAHEAD + Duration::from_secs(1);
    st.draft = "ls".into();
    st.queue_draft_at(late - Duration::from_millis(500));
    out(&mut st, &mut b, b"Password: ");
    st.tick(&b, &recs, true, true, false, late);
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "");
    assert_eq!(st.draft, "ls");
}

// ── Keys typed before the yield decision (Neon #9) ───────────────────────

/// terraform's `Enter a value: ` yields only after QUESTION_QUIET. `yes`
/// typed in that window (the user read the question and answered) used to
/// land in the draft and stay there, the "dropped key on the yield frame".
/// It is the answer, so it goes to terraform at the yield.
#[test]
fn keys_typed_after_the_question_painted_answer_it() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "terraform apply");
    st.typeahead = None; // (no submission rule in play: this is the answer rule alone)
    let late = out(&mut st, &mut b, b"  Enter a value: ");
    let wake = st.tick(&b, &recs, true, true, false, late);
    assert_eq!(st.mode, ComposerMode::Compose, "still inside the quiet window");
    assert!(wake.is_some());
    st.draft = "yes".into(); // typed in the frames before the yield
    st.queue_draft_at(late + Duration::from_millis(150)); // and Enter
    st.draft = "y".into(); // and the start of whatever came next
    st.tick(&b, &recs, true, true, false, late + QUESTION_QUIET + Duration::from_millis(400));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "yes\ry", "every key reached terraform, in order");
    assert_eq!(st.draft, "");
}

/// A command half-typed in the editor when a question appears stays the
/// user's: only a draft that was blank when the question landed is read as
/// its answer.
#[test]
fn a_half_typed_command_is_never_sent_to_a_question() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "terraform apply");
    st.typeahead = None;
    st.draft = "git pu".into();
    let late = out(&mut st, &mut b, b"  Enter a value: ");
    st.tick(&b, &recs, true, true, false, late);
    st.draft = "git pull".into();
    st.tick(&b, &recs, true, true, false, late + QUESTION_QUIET + Duration::from_millis(400));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "");
    assert_eq!(st.draft, "git pull");
}

/// A y/n confirm in its SHAPE_QUIET window: `y` typed then goes to it.
#[test]
fn a_confirm_answered_inside_its_quiet_window_gets_the_answer() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "apt install nginx");
    st.typeahead = None;
    let late = out(&mut st, &mut b, b"Do you want to continue? [Y/n] ");
    // The question landed on this frame and the user's `y` with it: the
    // tick runs before the editor takes the frame's keys.
    st.tick(&b, &recs, true, true, false, late);
    st.draft = "y".into();
    st.tick(&b, &recs, true, true, false, late + SHAPE_QUIET);
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "y");
}

// ── The hidden-cursor yield's release edge ───────────────────────────────

/// A spinner bot (or a leaked `?25l`) that logs every few seconds read as
/// an inline UI after 500ms of quiet, and the editor was gone for the rest
/// of the run: typing reached the bot's tty and ran in the shell when it
/// exited. Its next log line, with no key to answer, releases the yield,
/// and the editor never flaps back out during the same run.
#[test]
fn a_hidden_cursor_bot_that_keeps_logging_gets_the_editor_back() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "python3 bot.py");
    let t2 = out(&mut st, &mut b, b"\x1b[?25lstarting\r\n");
    st.tick(&b, &recs, true, true, false, t2);
    assert_eq!(st.mode, ComposerMode::Compose, "output just landed");
    st.tick(&b, &recs, true, true, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "read as an inline UI");
    // The bot logs again on its own.
    out(&mut st, &mut b, b"INFO tick 1\r\n");
    let t3 = t2 + Duration::from_secs(3);
    st.tick(&b, &recs, true, true, false, t3);
    assert_eq!(st.mode, ComposerMode::Compose, "the editor is back");
    assert!(st.want_focus, "and takes the keyboard");
    // Quiet again with the cursor still hidden: no second yield this run.
    st.tick(&b, &recs, true, true, false, t3 + HIDDEN_QUIET * 4);
    assert_eq!(st.mode, ComposerMode::Compose, "no flapping");
}

/// An inline UI that answers a key with a new row (an inquirer step, an Ink
/// list growing) is NOT released: growth that follows the user's key is the
/// program answering it.
#[test]
fn an_inline_ui_answering_a_key_keeps_the_keyboard() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "npx create-thing");
    out(&mut st, &mut b, b"\x1b[?25l  Scaffolding project\r\n");
    let t2 = t1 + Duration::from_secs(1);
    st.tick(&b, &recs, true, true, false, t2);
    st.tick(&b, &recs, true, true, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    let key = t2 + Duration::from_secs(2);
    st.on_raw_input(key);
    out(&mut st, &mut b, b"  > option two\r\n");
    st.tick(&b, &recs, true, true, false, key + Duration::from_millis(40));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "the UI answered the key");
    st.tick(&b, &recs, true, true, false, key + Duration::from_secs(5));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "and nothing new arrived");
}

// ── The busy click ───────────────────────────────────────────────────────

/// A click on a bot's last log line (to select it, or "near the input")
/// used to give the bot the keyboard for its whole run. With no sign of a
/// reader, the editor keeps the keys and the lane says so; a click on a
/// prompt-shaped row the detector cannot classify still hands them over.
#[test]
fn a_busy_click_hands_over_only_with_reader_evidence() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "python3 bot.py");
    out(&mut st, &mut b, b"INFO tick 1\r\nINFO tick 2\r\n");
    let t2 = t1 + Duration::from_secs(5);
    st.tick(&b, &recs, true, true, false, t2);
    st.has_focus = false;
    assert!(!st.busy_click_yield(&b, &recs, true, t2), "a log stream reads no keys");
    assert_eq!(st.mode, ComposerMode::Compose);
    assert!(st.want_focus, "the click focuses the editor");
    assert_eq!(
        st.handover(t2),
        Some(Handover {
            to_program: false,
            cmd: Some("python3".into())
        }),
        "narrated: the keyboard stays here"
    );
    assert_eq!(st.handover(t2 + HANDOVER_NOTE), None, "the note expires");

    // A hidden cursor after a progress line is no reader either.
    out(&mut st, &mut b, b"\x1b[?25lDownloading 45%");
    assert!(!st.busy_click_yield(&b, &recs, true, t2 + Duration::from_secs(2)));
    out(&mut st, &mut b, b"\x1b[?25h\r\n");

    // A visible cursor parked after text, quiet: something is waiting.
    out(&mut st, &mut b, b"Continue with install [press y then enter] ");
    let t3 = t2 + Duration::from_secs(10);
    assert!(st.busy_click_yield(&b, &recs, true, t3));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(
        st.handover(t3),
        Some(Handover {
            to_program: true,
            cmd: Some("python3".into())
        })
    );
}

// ── Neon 02 adoptions ────────────────────────────────────────────────────

/// (Neon 02 #2) A host key is never accepted by type-ahead: `yes⏎` typed
/// blind behind `ssh newhost⏎`, inside the post-submit window, folds into
/// the draft. Accepting a host key happens after the fingerprint was seen.
#[test]
fn type_ahead_never_accepts_a_host_key() {
    let (mut b, mut st) = armed();
    let t = run(&mut st, &mut b, "ssh newhost");
    let recs = [open("ssh newhost")];
    st.tick(&b, &recs, true, true, false, t);
    assert!(st.post_submit.is_some(), "premise: inside the window");
    st.draft = "yes".into();
    st.queue_draft_at(t + Duration::from_millis(50));
    out(
        &mut st,
        &mut b,
        b"The authenticity of host 'newhost' can't be established.\r\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ",
    );
    st.tick(&b, &recs, true, true, false, t + Duration::from_millis(200));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    assert_eq!(sent(&mut st), "", "nothing answered the host key");
    assert_eq!(st.draft, "yes", "folded, visible");
}

/// (Neon 02 #5) The ⌨ take-back stages lines for a running program in a
/// visible editor. A password prompt ends it: the keys go to the program.
#[test]
fn a_password_prompt_ends_the_editor_take_back() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "./deploy.sh");
    let t2 = out(&mut st, &mut b, b"\x1b[?25lworking\r\n");
    st.tick(&b, &recs, true, true, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    st.toggle_keyboard_owner();
    assert!(st.editor_override(), "premise: the editor was taken back");
    out(&mut st, &mut b, b"\x1b[?25h[sudo] password for alice: ");
    st.tick(&b, &recs, true, true, false, t2 + Duration::from_secs(5));
    assert!(!st.editor_override(), "the take-back ended");
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "sudo has the keys");
}

/// (Neon 02 #6) ` sudo su` with bash's ignorespace emits no exec hook, so
/// the old prompt latch stays up. The password prompt still yields, and the
/// password typed ahead still reaches sudo.
#[test]
fn a_password_prompt_yields_even_when_the_exec_hook_never_came() {
    let (mut b, mut st) = armed();
    st.draft = " sudo su".into();
    let row = b.cursor_line();
    let _ = st.submit(&b, Some(row), Some("~"));
    let t = Instant::now();
    b.advance_live(b" sudo su\r\n"); // the echo, and no exec hook
    st.on_stream_events(b.hook_counters(), t);
    let recs: [BlockRec; 0] = [];
    st.tick(&b, &recs, true, true, false, t);
    assert!(st.at_prompt_latched(), "premise: the old latch is still up");
    st.draft = "hunter".into();
    out(&mut st, &mut b, b"[sudo] password for alice: ");
    st.tick(&b, &recs, true, true, false, t + Duration::from_millis(400));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "sudo has the keys");
    assert_eq!(sent(&mut st), "hunter");
    assert_eq!(st.draft, "");
}

/// (Neon 02 #13) Enters pressed a minute into a run (spacers) age out with
/// the queue: no bare `\r` fires at the prompt that finally comes back.
#[test]
fn stale_spacers_never_fire() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "python3 bot.py");
    st.push_spacer();
    let later = (Instant::now() + QUEUE_STALE).max(t1 + QUEUE_STALE) + Duration::from_secs(1);
    prompt_returns(&mut st, &mut b, later);
    st.tick(&b, &recs, true, true, false, later);
    let row = b.cursor_line();
    assert!(st.pump_pending(&b, Some(row), Some("~"), later).is_none());
    assert!(st.pending.is_empty(), "dropped (a spacer folds to nothing)");
}

/// The release edge also fires when the program turns its cursor back on
/// (its spinner finished) with no key of the user's to answer.
#[test]
fn a_restored_cursor_releases_the_hidden_cursor_yield() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "./sync.sh");
    let t2 = out(&mut st, &mut b, b"\x1b[?25l syncing ");
    st.tick(&b, &recs, true, true, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy));
    out(&mut st, &mut b, b"\r\x1b[K\x1b[?25h");
    st.tick(&b, &recs, true, true, false, t2 + Duration::from_secs(3));
    assert_eq!(st.mode, ComposerMode::Compose, "the editor is back");
}

/// The ⌨ take-back is not offered while the link is down.
#[test]
fn no_take_back_while_the_link_is_down() {
    let (mut b, mut st) = armed();
    let (recs, _) = busy(&mut st, &mut b, "./sync.sh");
    let t2 = out(&mut st, &mut b, b"\x1b[?25l syncing ");
    st.tick(&b, &recs, true, true, false, t2 + HIDDEN_QUIET + Duration::from_millis(5));
    assert!(kbd_toggle_available(&st, &b, true), "premise: offered");
    st.link_down = true;
    assert!(!kbd_toggle_available(&st, &b, true));
}

/// Neon #9's premise, pinned: egui's `request_focus` takes effect at once,
/// in the same frame. So on the frame the editor yields, the grid (which
/// asks for focus before it reads that frame's events) already has it, and
/// a key on the yield frame itself reaches the program. The keys that did
/// go astray were the ones typed in the frames between the question
/// painting and the yield decision (`keys_typed_after_the_question_painted_
/// answer_it`).
#[test]
fn a_focus_request_takes_effect_in_the_same_frame() {
    let ctx = egui::Context::default();
    let editor = Id::new("editor");
    let grid = Id::new("grid");
    let raw = || egui::RawInput {
        focused: true,
        ..Default::default()
    };
    let _ = ctx.run_ui(raw(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let r = ui.interact(Rect::from_min_size(Pos2::ZERO, Vec2::splat(10.0)), editor, Sense::click());
            r.request_focus();
        });
    });
    let mut same_frame = false;
    let _ = ctx.run_ui(raw(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let r = ui.interact(
                Rect::from_min_size(Pos2::new(0.0, 20.0), Vec2::splat(10.0)),
                grid,
                Sense::click(),
            );
            assert!(!r.has_focus(), "premise: the editor held focus");
            r.request_focus();
            same_frame = r.has_focus();
        });
    });
    assert!(same_frame, "the grid owns the keys on the yield frame itself");
}

// ── final-a: a cold-attached running command (after an update / restart) ──

/// The attach replay of a bot that was already running when the GUI came
/// up: its log in the grid (replayed, so no live hook edge), its block open.
fn cold_attached(log: &[u8], cmd: &str) -> (TermBackend, ComposerState, Vec<BlockRec>) {
    let mut b = TermBackend::new(GridSize {
        cols: 60,
        rows: 8,
        cell_width: 8.0,
        cell_height: 16.0,
    });
    b.set_stream_pos(0);
    b.enable_block_scan();
    b.advance(log);
    (b, ComposerState::default(), vec![open(cmd)])
}

/// THE update/restart hazard: the bot's tab came back Raw(Busy), so typing
/// `ls⏎` went into the bot's stdin and root's bash ran it when the bot
/// exited. With nothing on screen reading the keyboard, the tab gets the
/// busy editor instead: the keys queue for the next prompt, none reach the
/// PTY, and the editor takes focus (so the grid cursor goes hollow).
#[test]
fn a_cold_attached_bot_gets_the_busy_editor_not_its_stdin() {
    let (b, mut st, recs) = cold_attached(
        b"[12:00:01] filled 0.5 BTC\r\n[12:00:02] waiting for signal\r\n",
        "python3 bot.py",
    );
    let t = Instant::now();
    st.tick(&b, &recs, true, true, false, t);
    assert_eq!(st.mode, ComposerMode::Compose, "busy editor, not Raw(Busy)");
    assert!(st.want_focus, "the editor takes the keyboard");
    st.draft = "ls".into();
    st.queue_draft_at(t);
    st.tick(&b, &recs, true, true, false, t + Duration::from_secs(2));
    assert_eq!(st.mode, ComposerMode::Compose, "it holds (no demotion, no yield)");
    assert_eq!(sent(&mut st), "", "nothing reached the bot");
    assert_eq!(st.queued_lines(), vec![(0, "ls")], "queued for the next prompt");
    // A reconnect (`D2C::Reset`) is a cold attach again.
    st.toggle_keyboard_owner();
    st.on_reset();
    st.tick(&b, &recs, true, true, false, t + Duration::from_secs(3));
    assert_eq!(st.mode, ComposerMode::Compose, "the reset's attach is cold too");
}

/// With evidence of a reader (a question at the cursor) the keys stay the
/// program's, as for a busy click. And once a program has had the keyboard
/// (the yield), the editor does not take it back when the question goes.
#[test]
fn a_cold_attached_question_keeps_the_keys_and_never_flaps() {
    let (mut b, mut st, recs) = cold_attached(b"deploying\r\nContinue? [y/N] ", "./deploy.sh");
    let t = Instant::now() + SHAPE_QUIET;
    st.tick(&b, &recs, true, true, false, t);
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "the question owns the keys");
    // Not a question: promoted, then a question appears live and yields.
    let (mut b2, mut st2, recs2) = cold_attached(b"working\r\n", "./deploy.sh");
    st2.tick(&b2, &recs2, true, true, false, Instant::now());
    assert_eq!(st2.mode, ComposerMode::Compose);
    let at = out(&mut st2, &mut b2, b"Continue? [y/N] ");
    st2.tick(&b2, &recs2, true, true, false, at + SHAPE_QUIET + Duration::from_millis(50));
    assert_eq!(st2.mode, ComposerMode::Raw(RawReason::Busy), "the question yields");
    let at = out(&mut st2, &mut b2, b"y\r\nshipping\r\n");
    st2.tick(&b2, &recs2, true, true, false, at + Duration::from_secs(1));
    assert_eq!(st2.mode, ComposerMode::Raw(RawReason::Busy), "no flap back to the editor");
    // The user typing to the program directly is a choice, too.
    let at = out(&mut st, &mut b, b"y\r\nshipping\r\n");
    st.on_raw_input(at);
    st.tick(&b, &recs, true, true, false, at + Duration::from_secs(1));
    assert_eq!(st.mode, ComposerMode::Raw(RawReason::Busy), "raw typing keeps it raw");
}

// ── final-a: type-ahead behind a credential opener that never asked ──────

/// `sudo su⏎hunter2⏎` where sudo does NOT ask (cached credentials,
/// NOPASSWD): root's prompt comes back and the pump used to run `hunter2`
/// as a root command (into root's history, Pulse's blocks, the remote
/// hist). It folds into the draft, masked, and never runs on its own.
#[test]
fn a_password_typed_ahead_when_sudo_does_not_ask_never_runs() {
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "sudo su");
    let typed = t1 + Duration::from_millis(200);
    st.draft = "hunter2".into();
    assert!(st.mask_draft(typed), "typed in the credential window: painted masked");
    st.queue_draft_at(typed);
    let (i, _) = st.queued_lines()[0];
    assert!(st.queued_suspect(&st.pending[i]), "its queue row paints masked");
    // Root's prompt, no password asked.
    let back = t1 + Duration::from_millis(600);
    let mut d = b"\r\n".to_vec();
    d.extend(hook("pre", r#"{"e":0,"n":2,"d":"/root"}"#));
    d.extend_from_slice(b"root@box:~# \x1b]133;B\x07");
    b.advance_live(&d);
    st.on_stream_events(b.hook_counters(), back);
    st.tick(&b, &recs, true, true, false, back);
    let row = b.cursor_line();
    assert!(st.pump_pending(&b, Some(row), Some("/root"), back).is_none(), "never run");
    assert!(st.take_submit_cmd().is_none());
    assert_eq!(sent(&mut st), "");
    assert_eq!(st.draft, "hunter2", "folded into the draft, not lost");
    assert!(st.pending.is_empty());
    assert!(st.mask_draft(back + SECRET_TYPEAHEAD * 2), "still masked after the window");
    // Emptied, it is an ordinary draft again.
    st.draft.clear();
    st.tick(&b, &recs, true, true, false, back + SECRET_TYPEAHEAD * 2);
    assert!(!st.mask_draft(back + SECRET_TYPEAHEAD * 2));
}

/// An ordinary command's queue still pumps (the rule is the opener's).
#[test]
fn only_credential_openers_hold_their_type_ahead() {
    assert!(credential_opener("sudo su"));
    assert!(credential_opener("FOO=1 sudo -i"));
    assert!(credential_opener("/usr/bin/ssh prod-bot-1"));
    assert!(credential_opener("su -"));
    assert!(credential_opener("docker login ghcr.io"));
    assert!(credential_opener("mysql -u root -p"));
    assert!(credential_opener("passwd"));
    assert!(!credential_opener("cargo build"));
    assert!(!credential_opener("docker ps"));
    assert!(!credential_opener("mysql -u root"));
    assert!(!credential_opener("sudoku"));
    let (mut b, mut st) = armed();
    let (recs, t1) = busy(&mut st, &mut b, "cargo build");
    st.draft = "cargo test".into();
    st.queue_draft_at(t1 + Duration::from_millis(200));
    assert!(!st.queued_suspect(&st.pending[0]));
    assert!(!st.mask_draft(t1));
    let back = t1 + Duration::from_millis(600);
    prompt_returns(&mut st, &mut b, back);
    st.tick(&b, &recs, true, true, false, back);
    let row = b.cursor_line();
    assert!(st.pump_pending(&b, Some(row), Some("~"), back).is_some(), "it runs, as before");
}
