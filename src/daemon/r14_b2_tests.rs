//! Round 14, section B2: nested-hook held input (`sudo su` in a Pulse ssh
//! terminal) — production-path tests. Each forces its interleaving with the
//! real entry points (the input path, the payload send, the pump, the hook
//! ingest, the reattach release) and testpoint barriers (never a sleep),
//! asserts the premise it needs (a witness that the competing worker
//! reached the contested point), and fails when the fix it pins is
//! reverted (the mutations are recorded in `scratchpad/r14-b2.md`).
//!
//! A child of `nesthook`: the injection's own state is read directly.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, test_core};
use crate::daemon::{blocks, persist, testpoint};

// ───────────────────────────── rig ─────────────────────────────

const WAIT: Duration = Duration::from_secs(60);

fn text(buf: &Arc<parking_lot::Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

fn status(core: &Core, id: Uuid) -> crate::state::PersistStatus {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default()
}

fn discard(core: &Core, id: Uuid) -> Option<crate::state::DiscardEvent> {
    status(core, id).discard
}

fn phase(core: &Core, id: Uuid) -> Option<Phase> {
    core.nesthooks.lock().get(&id).map(|e| e.phase)
}

fn waiting(core: &Core, id: Uuid) -> Option<AckWait> {
    core.nesthooks.lock().get(&id).map(|e| e.waiting)
}

fn held(core: &Core, id: Uuid) -> Vec<u8> {
    core.nesthooks.lock().get(&id).map(|e| e.held.clone()).unwrap_or_default()
}

/// A Pulse ssh terminal (its PTY child IS the ssh: the spawn, 3, is the
/// evidence) with the outer shell `OUT` hooked and `sudo su` witnessed: its
/// hook injection armed at depth 1 (the main use case).
fn ssh_tab(core: &Arc<Core>, id: Uuid) {
    add_ssh_terminal(core, id);
    add_session(core, id, 3);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
    core.arm_nesthook(id, "sudo su");
    let ev = core.test_injection_evidence(id);
    assert!(matches!(ev, Some(Evidence::Spawn(3))), "premise: armed, the spawn is the evidence ({ev:?})");
}

/// One hook, through the production ingest (spawn 3).
fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
    core.on_block_event_of(id, Some(3), 0, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn init() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 42, shell: "bash".into(), home: "/root".into(), user: "root".into() }
}

fn pre() -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/root".into(), native: None }
}

/// A PTY writer that, on the FIRST write carrying `pat`, stops at testpoint
/// `at` (a write blocked by backpressure) — then fails it (`fail`) or takes
/// it. Everything else is taken.
struct Paused {
    id: Uuid,
    buf: Arc<parking_lot::Mutex<Vec<u8>>>,
    pat: &'static [u8],
    at: &'static str,
    fail: bool,
    armed: bool,
}

impl std::io::Write for Paused {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.armed && b.windows(self.pat.len()).any(|w| w == self.pat) {
            self.armed = false;
            testpoint::hit_for(self.at, self.id);
            if self.fail {
                return Err(std::io::Error::other("injected: the PTY write failed part-way"));
            }
        }
        self.buf.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn paused_writer(core: &Core, id: Uuid, pat: &'static [u8], at: &'static str, fail: bool) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(parking_lot::Mutex::new(Box::new(Paused { id, buf: buf.clone(), pat, at, fail, armed: true })));
    }
    buf
}


// ─────────────── item 1(c): a payload-writing reader stays protected ───────────────

/// B2-1c (Astra 4c): PAUSE INSIDE A FAILING PAYLOAD WRITE, CANCEL, RESUME.
/// The payload's second line blocks (the writer paused inside it), a
/// stand-down arrives meanwhile, then the write fails part-way. R13 had
/// moved the entry to `AwaitInit` before writing — "nothing parked" — so
/// the cancellation removed it under the map alone and the failed write
/// found nothing to quarantine: the user's next line went into the
/// unfinished reads. Now `Payload` is an exposed reader: the cancellation
/// waits for the writer (witnessed at its acquisition), the failed write
/// quarantines the SAME entry, and later input is discarded and said.
#[test]
fn a_cancel_during_a_failing_payload_write_never_unprotects_its_reader() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.test_enter_reads(id);
    let serial = core.test_injection(id).map(|(s, _)| s).expect("premise: armed");
    assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held, "premise: held in the reads");
    let out = paused_writer(&core, id, b"#pc:", "test-payload-paused", true);
    let (inside, resume) = testpoint::pause_for("test-payload-paused", id);
    let c = core.clone();
    let payload = std::thread::spawn(move || c.test_send_payload(id));
    inside.recv_timeout(WAIT).expect("premise: the payload write is blocked inside its second line");
    assert!(matches!(phase(&core, id), Some(Phase::Payload)), "premise: the reader is exposed while its payload is written");
    let removal = testpoint::arm_any(&["remove-writer", "remove-fast"], id);
    let c = core.clone();
    let cancel = std::thread::spawn(move || c.cancel_nesthook(id, "test stand-down"));
    let reached = removal.recv_timeout(WAIT).expect("witness: the stand-down reached its removal decision");
    resume.send(()).expect("resume");
    join_within(payload, 60, "the payload send");
    join_within(cancel, 60, "the stand-down");
    assert_eq!(reached, "remove-writer", "the stand-down waits for the payload's writer — never removes an exposed reader under the map alone");
    assert!(text(&out).contains("#pb:"), "premise: the payload was written part-way");
    assert!(core.nesthook_quarantined(id), "the failed write quarantined its reader");
    assert_eq!(core.test_injection(id).map(|(s, _)| s), Some(serial), "the SAME injection");
    assert!(!text(&out).contains("echo MARK"), "what was held never follows a partial payload");
    assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Held);
    assert!(!text(&out).contains("ls\r"), "the next line never reaches the unfinished reads");
    let d = discard(&core, id).expect("said");
    assert_eq!((d.total, d.reason.as_str()), (13, "quarantined"), "the held line and the next one, said once each");
}

/// B2-1c (Astra 4c): an acknowledgement read while the payload's LAST line
/// is still being written (a fast shell answers before the writer records
/// that it wrote it) is the injection's own: it counts, and what waited is
/// released at once — not left for INIT_TIMEOUT and discarded.
#[test]
fn an_acknowledgement_read_while_the_payload_is_written_counts() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let tok = core.test_ack_token(id).expect("premise: an injection");
    core.test_enter_reads(id);
    assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held);
    let out = paused_writer(&core, id, b"#pe:", "test-last-line", false);
    let (inside, resume) = testpoint::pause_for("test-last-line", id);
    let c = core.clone();
    let payload = std::thread::spawn(move || c.test_send_payload(id));
    inside.recv_timeout(WAIT).expect("premise: the payload's last line is being written");
    assert!(matches!(phase(&core, id), Some(Phase::Payload)), "premise: still writing");
    hook(&core, id, &tok, init());
    resume.send(()).expect("resume");
    join_within(payload, 60, "the payload send");
    assert_eq!(core.nesthooks.lock().get(&id).and_then(|e| e.ack), Some(Ack::Hooks), "the acknowledgement counted");
    assert!(matches!(phase(&core, id), Some(Phase::Hooked)), "hooked once the payload is all out");
    core.pump_nesthook();
    let o = text(&out);
    let at = o.find("echo MARK\r").expect("released");
    assert!(at > o.find("#pe:").expect("the payload"), "after the payload");
}

/// B2-1c (Astra 4c): a typed reattach's "the depth is hooked" marker
/// (`nesthook_on_init`) arriving while the reader is typed (parked in its
/// reads) leaves it parked: a stand-down then still completes the reads
/// under the writer. R13 set `Hooked` over it, and the stand-down removed
/// the entry under the map alone — no completion, the reads left waiting
/// for the user's next lines.
#[test]
fn a_reattach_marker_never_unparks_a_typed_reader() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.test_enter_reads(id);
    let out = capture_writes(&core, id);
    core.nesthook_on_init(id, 1);
    assert!(matches!(phase(&core, id), Some(Phase::AwaitEcho { .. })), "the reader stays parked");
    core.cancel_nesthook(id, "test stand-down");
    assert!(core.test_injection(id).is_none(), "premise: stood down");
    assert!(text(&out).contains(" : ' #pe:"), "its reads got their neutral completion: {:?}", text(&out));
}

// ─────────────── item 1(b): the wait comes from the phase ───────────────

/// B2-1b (Astra 4b): WITH AN EMPTY BUFFER, THE FIRST CHUNK ARRIVES BETWEEN
/// THE PAYLOAD AND THE ACK. Nothing was typed during the reads; the payload
/// goes out; then the user types. R13 entered the wait only when bytes were
/// held, so that first chunk went through `Open` — to whatever shell took
/// the payload (a parent that took the no-op lines included). Now it waits
/// for the injected shell's own acknowledgement: delivered after it
/// (`ack`), discarded and said when the parent's prompt comes instead.
#[test]
fn with_nothing_held_the_first_chunk_after_the_payload_waits_for_the_acknowledgement() {
    for leg in ["ack", "parent"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = capture_writes(&core, id);
        core.test_send_payload(id);
        assert!(text(&out).contains("#pe:"), "{leg}: premise: the payload went out");
        assert!(held(&core, id).is_empty(), "{leg}: premise: nothing was held at the payload");
        assert!(matches!(phase(&core, id), Some(Phase::AwaitInit { .. })), "{leg}: premise: after the payload, before any acknowledgement");
        assert_eq!(core.write_user_input(id, b"rm -rf X\r", "test").expect("input"), Delivery::Held, "{leg}: the first chunk waits");
        assert!(!text(&out).contains("rm -rf X"), "{leg}: never written before the acknowledgement");
        match leg {
            "ack" => hook(&core, id, &tok, init()),
            _ => hook(&core, id, "OUT", pre()),
        }
        core.pump_nesthook();
        let o = text(&out);
        if leg == "ack" {
            let at = o.find("rm -rf X\r").expect("ack: delivered once acknowledged");
            assert!(at > o.find("#pe:").expect("the payload"), "after the payload");
        } else {
            assert!(!o.contains("rm -rf X"), "parent: never typed into the shell it fell back to");
            assert_eq!(discard(&core, id).map(|d| d.delta), Some(9), "parent: said");
        }
    }
}

// ─────────────── item 1(a): delayed input reaches only the acknowledged shell ───────────────

/// B2-1a (Astra 4a): THE CHILD EXITS WHILE THE HELD WRITE IS BLOCKED. Two
/// lines waited for the injected shell; it acknowledged; the release's
/// write of the first line blocks (backpressure). Meanwhile the shell
/// exits and the outer prompt is ingested. R13 had handed the whole buffer
/// to one write on one verdict: the second line ran in the outer shell.
/// Now each line is released on a verdict taken at its own write: the line
/// already handed over is what it is, the next one is discarded and said.
#[test]
fn a_shell_that_exits_while_its_held_write_blocks_never_gets_the_next_line() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let tok = core.test_ack_token(id).expect("premise: an injection");
    core.test_enter_reads(id);
    let out = paused_writer(&core, id, b"echo ONE", "test-held-blocked", false);
    assert_eq!(core.write_user_input(id, b"echo ONE\recho TWO\r", "test").expect("input"), Delivery::Held, "premise: held in the reads");
    core.test_send_payload(id);
    assert_eq!(waiting(&core, id), Some(AckWait::Hold), "premise: waiting for the acknowledgement");
    hook(&core, id, &tok, init());
    assert_eq!(core.nesthooks.lock().get(&id).and_then(|e| e.ack), Some(Ack::Hooks), "premise: acknowledged");
    let (blocked, go) = testpoint::pause_for("test-held-blocked", id);
    let c = core.clone();
    let release = std::thread::spawn(move || c.pump_nesthook());
    blocked.recv_timeout(WAIT).expect("premise: the release's first write is blocked");
    // The shell exits; the outer shell's prompt is ingested (on another
    // thread: whatever it waits on, it is not this test).
    let c = core.clone();
    let exit = std::thread::spawn(move || hook(&c, id, "OUT", pre()));
    join_within(exit, 60, "the outer prompt's ingest");
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.tokens().1.is_empty()), "witness: the exit was ingested while the write was blocked");
    go.send(()).expect("go");
    join_within(release, 60, "the release");
    let o = text(&out);
    assert!(o.contains("echo ONE\r"), "premise: the blocked line was handed over before the exit: {o:?}");
    assert!(!o.contains("echo TWO"), "the next line never reaches the shell it fell back to: {o:?}");
    let d = discard(&core, id).expect("said");
    assert_eq!((d.delta, d.reason.as_str()), (9, "owner-left"));
}

/// B2-1a (Astra 4a): INGEST DELAY. The shell acknowledged, but the ingest
/// still has bytes read off the PTY it has not processed (an exit could be
/// among them): nothing is released until it caught up. Legs:
///   * `caught-up`: then still in front — delivered;
///   * `exit-queued`: the queued bytes were the outer prompt — discarded;
///   * `never`: the ingest never catches up within `RELEASE_DRAIN_MAX` of
///     the watermark it waits for (R15; R14: of the acknowledgement) —
///     discarded.
///
/// R13 judged on whatever had been ingested a pump tick after the ack.
/// R15: the lag is the spawn's ingest watermark (`IngestMarks`, as the
/// reader and ingest threads advance it), no longer `in_flight`.
#[test]
fn delayed_input_waits_for_the_ingest_to_catch_up() {
    for leg in ["caught-up", "exit-queued", "never"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        core.test_enter_reads(id);
        let out = capture_writes(&core, id);
        assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held);
        core.test_send_payload(id);
        hook(&core, id, &tok, init());
        let marks = ingest_marks(id, 3);
        marks.note_read(5);
        core.pump_nesthook();
        assert!(!text(&out).contains("echo MARK"), "{leg}: nothing released while the ingest is behind");
        assert_eq!(held(&core, id), b"echo MARK\r", "{leg}: still held, in order");
        assert_eq!(waiting(&core, id), Some(AckWait::Hold), "{leg}: still waiting");
        match leg {
            "caught-up" => marks.note_done(5),
            "exit-queued" => {
                hook(&core, id, "OUT", pre());
                marks.note_done(5);
            }
            _ => {
                if let Some(e) = core.nesthooks.lock().get_mut(&id) {
                    e.drain_mark = e.drain_mark.and_then(|(m, t)| t.checked_sub(RELEASE_DRAIN_MAX).map(|t| (m, t)));
                }
            }
        }
        core.pump_nesthook();
        let o = text(&out);
        if leg == "caught-up" {
            assert!(o.contains("echo MARK\r"), "{leg}: delivered: {o:?}");
            assert!(discard(&core, id).is_none());
        } else {
            assert!(!o.contains("echo MARK"), "{leg}: discarded: {o:?}");
            assert_eq!(discard(&core, id).map(|d| d.delta), Some(10), "{leg}: said");
        }
    }
}

// ─────────────── item 1: lane off — the same proven-reader rule ───────────────

/// B2-1 (Neon 1 R13-3): with `PULSE_TYPED_LANE` unset, a typed `ssh host`
/// in a pwsh tab runs no census (the deferred lane's evidence) and its
/// injection's evidence is the tab's spawn — which vouches only for an
/// acknowledged shell. Control: the lane on — the census starts, `Watched`.
#[test]
fn with_the_typed_lane_off_a_typed_ssh_runs_no_census() {
    for lane_on in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_typed_tab(&core, id, "ssh u@h");
        if !lane_on {
            persist::test_typed_lane_env(id, None);
        }
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
        core.arm_nesthook(id, "ssh u@h");
        let ev = core.test_injection_evidence(id);
        assert!(ev.is_some(), "lane_on={lane_on}: premise: armed");
        assert_eq!(matches!(ev, Some(Evidence::Spawn(3))), !lane_on, "lane_on={lane_on}: the spawn is the evidence exactly when the lane is off ({ev:?})");
        let census = testpoint::trace_for(id).contains(&"episode-census");
        assert_eq!(census, lane_on, "lane_on={lane_on}: the census runs only with the lane on");
    }
}

/// B2-1 (Neon 1 R13-3, Astra 4): a typed ssh's OWN hop (`Watched`, the
/// first depth) released its held input right after the payload (`own_hop`). With
/// the lane off that census-bound evidence is no proof: the bytes wait for
/// the shell's exact, live acknowledgement. Control: the lane on — written
/// after the payload, as before.
#[test]
fn with_the_typed_lane_off_own_hop_evidence_waits_for_the_proven_reader() {
    for lane_on in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_typed_tab(&core, id, "ssh u@h");
        if !lane_on {
            persist::test_typed_lane_env(id, None);
        }
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        core.test_injection_holding(id, 1, b"echo MARK\r");
        assert!(matches!(core.test_injection_evidence(id), Some(Evidence::Watched(3, ref w)) if w.len() == 1), "premise: the hop's own ssh, running");
        let out = capture_writes(&core, id);
        core.test_send_payload(id);
        assert!(text(&out).contains("#pe:"), "premise: the payload went out");
        let after_payload = text(&out).contains("echo MARK\r");
        assert_eq!(after_payload, lane_on, "lane_on={lane_on}: released right after the payload only with the lane on");
        if !lane_on {
            assert_eq!(waiting(&core, id), Some(AckWait::Hold), "waits for the acknowledgement");
            core.test_ack_init(id);
            core.pump_nesthook();
            assert!(text(&out).contains("echo MARK\r"), "released once the shell acknowledged");
        }
    }
}

// ─────────────── item 2: structured discard events ───────────────

/// B2-2 (Astra 14, Neon 1 R13-2, Neon 2 F1): DISCARDS 3, 3, 1 THROUGH
/// PRODUCTION FLUSHES (a quarantined reader, three typed chunks, each
/// write's own flush; no absent snapshot in between). Each is ONE event:
/// serials +1, deltas 3, 3, 1, totals 3, 6, 7, one episode — and the hover
/// note says the episode's total. R13 replaced the count (3, 3, 1: the
/// second said nothing new, the third shrank it). A discard of another
/// episode (a reattach window's) starts again from its own delta.
#[test]
fn discards_3_3_1_are_three_events_through_production_flushes() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.test_enter_reads(id);
    let out = paused_writer(&core, id, b"#pz:", "test-unused-pause", true);
    core.test_send_payload(id);
    assert!(core.nesthook_quarantined(id), "premise: a quarantined reader");
    assert!(discard(&core, id).is_none(), "premise: nothing discarded yet");
    let mut seen = Vec::new();
    for chunk in [&b"ab\r"[..], b"cd\r", b"e"] {
        assert_eq!(core.write_user_input(id, chunk, "test").expect("input"), Delivery::Held);
        seen.push(discard(&core, id).expect("an event per flush"));
    }
    assert!(!text(&out).contains("ab\r"), "premise: nothing was written");
    let deltas: Vec<u64> = seen.iter().map(|d| d.delta).collect();
    let totals: Vec<u64> = seen.iter().map(|d| d.total).collect();
    assert_eq!(deltas, [3, 3, 1]);
    assert_eq!(totals, [3, 6, 7]);
    assert_eq!(seen[1].serial, seen[0].serial + 1);
    assert_eq!(seen[2].serial, seen[1].serial + 1);
    assert!(seen.iter().all(|d| d.episode == seen[0].episode && d.reason == "quarantined"), "{seen:?}");
    assert_eq!(status(&core, id).note, undelivered_note(7), "the hover note says the episode's total");
    // Another episode: a reattach window whose input finds no session.
    persist::test_install_held(&core, id, 3);
    persist::test_hold_replaying(&core, id, b"pwd\r", Duration::ZERO);
    let epoch = persist::test_epoch(&core, id);
    core.sessions.lock().remove(&id);
    assert!(core.persist_release_window(id, epoch, "test", true, None), "premise: the window closed");
    let d = discard(&core, id).expect("said");
    assert_eq!((d.serial, d.delta, d.total, d.reason.as_str()), (seen[2].serial + 1, 4, 4, "no-writer"));
    assert_ne!(d.episode, seen[0].episode, "a new episode");
    core.persist.lock().remove(&id);
    persist::PersistFile::delete(id);
}

/// B2-2 (Astra 14): an OVERFLOW whose payload write fails: the chunk that
/// outgrew the hold is counted ONCE (R13: inside the payload's failure AND
/// again by its caller).
#[test]
fn an_overflow_whose_payload_fails_is_counted_once() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    core.test_enter_reads(id);
    assert_eq!(core.write_user_input(id, b"ab\r", "test").expect("input"), Delivery::Held);
    let _out = paused_writer(&core, id, b"#pc:", "test-unused-pause-2", true);
    let big = vec![b'x'; HOLD_CAP];
    assert_eq!(core.write_user_input(id, &big, "test").expect("input"), Delivery::Held, "premise: the overflow flushed a payload that failed");
    assert!(core.nesthook_quarantined(id), "premise: the payload failed part-way");
    let d = discard(&core, id).expect("said");
    assert_eq!(d.delta, (3 + HOLD_CAP) as u64, "each chunk counted once");
}

/// B2-2 (Astra 14): a reattach window closing with NO writer (the session
/// gone) said what it dropped. R13 cleared the hold silently.
#[test]
fn a_reattach_window_closed_with_no_writer_is_said() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 3);
    persist::test_hold_replaying(&core, id, b"ls\r", Duration::ZERO);
    let epoch = persist::test_epoch(&core, id);
    core.sessions.lock().remove(&id);
    assert!(core.persist_release_window(id, epoch, "test", true, None), "premise: the window closed");
    let d = discard(&core, id).expect("said");
    assert_eq!((d.delta, d.reason.as_str()), (3, "no-writer"));
    assert_eq!(status(&core, id).note, undelivered_note_for(3, reason::NO_WRITER), "R16 (Astra 13): the hover note says why");
    core.persist.lock().remove(&id);
    persist::PersistFile::delete(id);
}

/// B2-2 (Opus A low): THE HOVER NOTE EXPIRES. The undelivered segment (and
/// the event) age out after `DISCARD_TTL`, through the pump's shared
/// upkeep; the note's own reason stays. R13's segment never went away.
#[test]
fn the_undelivered_note_expires() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    add_journal(&core, id);
    core.persist_status(id, |s| s.note = "not persistent: the host refused".into());
    note_discard(id, b"ls\r", DiscardEp::Other, reason::UNOWNED);
    core.flush_undelivered_notice(id);
    let with = format!("not persistent: the host refused · {}", undelivered_note(3));
    assert_eq!(status(&core, id).note, with, "premise: said");
    core.pump_nesthook();
    assert_eq!(status(&core, id).note, with, "kept while young");
    assert!(discard(&core, id).is_some());
    core.test_age_discard(id, DISCARD_TTL);
    core.pump_nesthook();
    assert_eq!(status(&core, id).note, "not persistent: the host refused", "the segment aged out; the reason stays");
    assert!(discard(&core, id).is_none(), "and the event with it");
}

// ─────────────── item 1(c): a competing release respects the reader ───────────────

/// B2-1c (Astra 4c): a reattach window's release (`persist_release_window`)
/// with the nested reader parked in its reads, or with input waiting for
/// the injected shell's acknowledgement, never writes through it: the
/// injection admits the bytes as it admits typed input (held behind its
/// payload). R13 checked only for a quarantine. Control: no injection —
/// written.
#[test]
fn a_reattach_release_never_writes_through_a_parked_reader() {
    for leg in ["reads", "await-ack", "none"] {
        let core = test_core();
        let id = Uuid::new_v4();
        if leg == "none" {
            add_ssh_terminal(&core, id);
            add_session(&core, id, 3);
            add_journal(&core, id);
        } else {
            ssh_tab(&core, id);
            core.test_enter_reads(id);
        }
        let out = capture_writes(&core, id);
        if leg == "await-ack" {
            core.test_send_payload(id);
            assert_eq!(waiting(&core, id), Some(AckWait::Hold), "premise: waiting for the acknowledgement");
        }
        persist::test_install_held(&core, id, 3);
        persist::test_hold_replaying(&core, id, b"echo RW\r", Duration::ZERO);
        let epoch = persist::test_epoch(&core, id);
        assert!(core.persist_release_window(id, epoch, "test", true, None), "{leg}: premise: the window closed");
        let o = text(&out);
        if leg == "none" {
            assert!(o.contains("echo RW\r"), "control: written");
        } else {
            assert!(!o.contains("echo RW"), "{leg}: never written through the reader: {o:?}");
            assert_eq!(held(&core, id), b"echo RW\r", "{leg}: held behind the injection");
        }
        core.persist.lock().remove(&id);
        persist::PersistFile::delete(id);
    }
}
