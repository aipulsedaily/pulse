//! Round 13, section B2: nested-hook injection and held input —
//! production-path tests. Each forces its interleaving with the real entry
//! points (the hook ingest, the holder-verb dispatch, the input path, the
//! pump) or a testpoint barrier (never a sleep), asserts its premise, and
//! fails when the fix it pins is reverted (the mutations are recorded in
//! `scratchpad/r13-b2.md`).
//!
//! A child of `nesthook`: the injection's own state (its wait, its
//! acknowledgement, its quarantine) is read directly.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, capture_writes, join_within, test_core};
use crate::daemon::{blocks, persist, testpoint};

// ───────────────────────────── rig ─────────────────────────────

fn text(buf: &Arc<parking_lot::Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

/// Terminal `id`'s status line now.
fn note(core: &Core, id: Uuid) -> String {
    core.state.lock().terminal(id).and_then(|t| t.persist.as_ref().map(|p| p.note.clone())).unwrap_or_default()
}

/// A Pulse ssh terminal (its PTY child IS the ssh: the spawn, 3, is all the
/// evidence there is — the `sudo su` case) with the outer shell `OUT` hooked
/// and `sudo su` witnessed: its hook injection armed at depth 1.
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

/// The reader is typed (the shell parked in its reads), `typed` is typed
/// and held, the payload goes out: the bytes wait for the shell's
/// acknowledgement. Returns what the PTY received.
fn held_then_payload(core: &Arc<Core>, id: Uuid, typed: &[u8]) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    core.test_enter_reads(id);
    let out = capture_writes(core, id);
    assert_eq!(core.write_user_input(id, typed, "test").expect("input"), Delivery::Held, "premise: held in the reads");
    core.test_send_payload(id);
    assert!(text(&out).contains("#pe:"), "premise: the payload went out");
    assert_eq!(waiting(core, id), Some(AckWait::Hold), "premise: the bytes wait for the acknowledgement");
    out
}

fn waiting(core: &Core, id: Uuid) -> Option<AckWait> {
    core.nesthooks.lock().get(&id).map(|e| e.waiting)
}

/// One hook, through the production ingest (`gen`: the spawn it was read
/// from).
fn hook(core: &Core, id: Uuid, gen: Option<u64>, token: &str, verb: blocks::HookVerb) {
    core.on_block_event_of(id, gen, 0, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn init() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 42, shell: "bash".into(), home: "/root".into(), user: "root".into() }
}

fn pre() -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/root".into(), native: None }
}

/// The nested reader's "no hooks here" note (Section A's wire, agreed:
/// `hnote` under the injection's own token), through the production
/// holder-verb dispatch.
fn nohook_note(core: &Core, id: Uuid, gen: u64, token: &str, why: &str) {
    let json = format!(r#"{{"v":1,"kind":"nohook","why":"{why}"}}"#);
    core.on_holder_event(id, gen, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: token.into(),
        verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: json.into_bytes() },
        offset_in_chunk: 0,
    });
}

/// A PTY writer that fails the FIRST write carrying `pat` (a write that
/// dies part-way through the lines), then takes everything again — so a
/// later write is refused only by Pulse, never by the writer.
struct FailOnce {
    buf: Arc<parking_lot::Mutex<Vec<u8>>>,
    pat: &'static [u8],
    armed: bool,
}

impl std::io::Write for FailOnce {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if self.armed && b.windows(self.pat.len()).any(|w| w == self.pat) {
            self.armed = false;
            return Err(std::io::Error::other("injected: the PTY write failed part-way"));
        }
        self.buf.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fail_once(core: &Core, id: Uuid, pat: &'static [u8]) -> Arc<parking_lot::Mutex<Vec<u8>>> {
    let buf = Arc::new(parking_lot::Mutex::new(Vec::new()));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(parking_lot::Mutex::new(Box::new(FailOnce { buf: buf.clone(), pat, armed: true })));
    }
    buf
}

// ─────────────── item 1: an exact, live acknowledgement; the wait is its own state ───────────────

/// B2-1 (Astra 8): OVERFLOW, THEN ANOTHER CHUNK. A paste typed into the
/// reads waits for the injected shell's acknowledgement; the next chunk
/// outgrows the hold and is discarded with it — and the chunk after that
/// (the paste's tail) must not go through: R12 judged the wait by the
/// hold's LENGTH, which the discard had just emptied, so the tail was
/// written at once, before any acknowledgement. Once the acknowledgement
/// comes, the wait ends (nothing of the discarded paste is released) and
/// input flows again.
#[test]
fn an_overflow_never_lets_the_next_chunk_through_before_the_acknowledgement() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let tok = core.test_ack_token(id).expect("premise: an injection");
    let out = held_then_payload(&core, id, b"echo HEAD\r");
    let big = vec![b'a'; HOLD_CAP];
    assert_eq!(core.write_user_input(id, &big, "test").expect("input"), Delivery::Held, "premise: the overflow is discarded with the hold");
    assert_eq!(waiting(&core, id), Some(AckWait::Discard), "the wait outlives the bytes it discarded");
    assert_eq!(note(&core, id), undelivered_note(10 + HOLD_CAP), "the discard is said");
    assert_eq!(core.write_user_input(id, b"rm -rf TAIL\r", "test").expect("input"), Delivery::Held, "the paste's tail waits as well");
    assert_eq!(note(&core, id), undelivered_note(10 + HOLD_CAP + 12), "and so is the tail's (R14: the episode's total)");
    assert!(!text(&out).contains("TAIL"), "never written ahead of the acknowledgement");
    assert!(!text(&out).contains("HEAD"), "nor the head");
    // The shell acknowledges (its own `init`, through the ingest).
    hook(&core, id, Some(3), &tok, init());
    core.pump_nesthook();
    assert!(!text(&out).contains("TAIL") && !text(&out).contains("HEAD"), "a discarded paste is never released");
    assert_eq!(waiting(&core, id), Some(AckWait::No), "the acknowledgement ended the wait");
    assert_eq!(core.write_user_input(id, b"pwd\r", "test").expect("input"), Delivery::Written, "input flows again");
    assert!(text(&out).ends_with("pwd\r"));
}

/// B2-1 (Astra 8): only the injection's OWN acknowledgement, read LIVE,
/// releases what waits for it. Legs (each with input waiting after the
/// payload):
///   * `replayed`: the shell's own `init`, re-delivered inside a
///     reattach's replay window (the session's past) — not an ack;
///   * `older-spawn`: its token, read from an earlier spawn — not an ack;
///   * `stale-read`: the tab respawned (spawn 4 runs now); its token read
///     late from the injection's own spawn 3 — not an ack;
///   * `new-spawn`: the tab respawned; its token read from spawn 4, which
///     its shell does not live in — not an ack;
///   * `reattach-marker`: a typed reattach restored the depth
///     (`nesthook_on_init`, no token) — not an ack: what waits is dropped;
///   * `other-token`: an `init` at the same depth with another token;
///   * `live`: its own `init`, live — released, in order, after the
///     payload.
///
/// R12 took ANY `init` at the depth, in any phase, replayed or not.
#[test]
fn only_the_live_injections_own_acknowledgement_releases_held_input() {
    for leg in ["replayed", "older-spawn", "stale-read", "new-spawn", "reattach-marker", "other-token", "live"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        let out = held_then_payload(&core, id, b"echo MARK\r");
        assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Held, "{leg}: later input queues behind");
        match leg {
            "replayed" => {
                persist::test_install_held(&core, id, 3);
                persist::test_hold_replaying(&core, id, b"", Duration::ZERO);
                assert!(core.persist_replaying(id), "premise: inside the replay window");
                hook(&core, id, Some(3), &tok, init());
                // The window closes before the pump looks.
                core.persist.lock().remove(&id);
            }
            "older-spawn" => hook(&core, id, Some(2), &tok, init()),
            "stale-read" | "new-spawn" => {
                if let Some(s) = core.sessions.lock().get_mut(&id) {
                    s.gen = 4;
                }
                hook(&core, id, Some(if leg == "stale-read" { 3 } else { 4 }), &tok, init());
            }
            "reattach-marker" => core.nesthook_on_init(id, 1),
            "other-token" => core.nesthook_init_ack(id, 1, "0123456789abcdef", Some(3), false),
            _ => hook(&core, id, Some(3), &tok, init()),
        }
        let acked = core.nesthooks.lock().get(&id).and_then(|e| e.ack);
        assert_eq!(acked.is_some(), leg == "live", "{leg}: counted as the injection's acknowledgement?");
        core.pump_nesthook();
        let o = text(&out);
        if leg == "live" {
            let at = o.find("echo MARK\rls\r").expect("live: delivered, in order");
            assert!(at > o.find("#pe:").expect("the payload"), "after the payload");
            assert!(note(&core, id).is_empty(), "nothing to say");
        } else {
            assert!(!o.contains("echo MARK") && !o.contains("ls\r"), "{leg}: never released ({o:?})");
        }
        persist::PersistFile::delete(id);
    }
}

/// B2-1 (Astra 8): THE SHELL EXITS AFTER THE ACK. The injected shell
/// acknowledged (live, its own token), then left before the pump's write —
/// its parent's prompt (the depth-1 shell) or the outer shell's retired
/// it. What waited for it is judged at the WRITE, on the shell in front
/// then: discarded and said, never typed into the shell it fell back to.
/// Control: still in front — delivered.
#[test]
fn a_shell_that_acknowledged_and_left_never_receives_what_waited_for_it() {
    for leg in ["parent-prompt", "outer-prompt", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        // `sudo su` (N1), then `su - deploy` (T1, depth 2) — injected.
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["N1".into(), "T1".into()], true);
        core.test_injection_holding(id, 2, b"echo MARK\r");
        let out = capture_writes(&core, id);
        core.test_send_payload(id);
        assert_eq!(waiting(&core, id), Some(AckWait::Hold), "{leg}: premise: waiting for the acknowledgement");
        hook(&core, id, Some(3), "T1", init());
        assert_eq!(core.nesthooks.lock().get(&id).and_then(|e| e.ack), Some(Ack::Hooks), "{leg}: premise: acknowledged");
        match leg {
            "parent-prompt" => hook(&core, id, Some(3), "N1", pre()),
            "outer-prompt" => hook(&core, id, Some(3), "OUT", pre()),
            _ => {}
        }
        core.pump_nesthook();
        let delivered = text(&out).contains("echo MARK\r");
        assert_eq!(delivered, leg == "control", "{leg}");
        if leg != "control" {
            assert_eq!(note(&core, id), undelivered_note(10), "{leg}: said on the tab");
        }
    }
}

// ─────────────── item 2: a parked reader is kept until it is completed ───────────────

/// B2-2 (Astra 9): A PARTIAL NEUTRAL WRITE (and a partial payload write).
/// A stand-down of an injection whose reader is typed writes its neutral
/// completion; the write dies part-way. R12 had already removed the entry:
/// the user's next line went straight into the reads. Now the entry stays,
/// QUARANTINED: later input is discarded (and said), no new injection is
/// armed into it, an upload finisher writes nothing after it; once the
/// endpoint is known closed (the outer prompt), the quarantine lifts and
/// input flows. Control: the completion goes through — removed at once.
#[test]
fn a_reader_whose_completion_failed_part_way_is_quarantined_until_it_is_gone() {
    for leg in ["neutral", "payload", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        core.test_enter_reads(id);
        let serial = core.test_injection(id).map(|(s, _)| s).expect("premise: armed");
        assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held, "premise: held in the reads");
        let pat: &'static [u8] = match leg {
            "neutral" => b"#pc:",
            "payload" => b"#pz:",
            _ => b"\x00never\x00",
        };
        let out = fail_once(&core, id, pat);
        if leg == "payload" {
            core.test_send_payload(id);
        } else {
            core.cancel_nesthook(id, "test stand-down");
        }
        if leg == "control" {
            assert!(core.test_injection(id).is_none(), "control: completed, then removed");
            assert!(text(&out).contains(" : ' #pe:"), "control: the neutral completion went out");
            assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Written);
            assert!(text(&out).ends_with("ls\r"));
            continue;
        }
        assert!(core.nesthook_quarantined(id), "{leg}: the entry stays, quarantined");
        assert_eq!(core.test_injection(id).map(|(s, _)| s), Some(serial), "{leg}: the SAME injection");
        assert!(!text(&out).contains("echo MARK"), "{leg}: what was held never follows a partial write");
        assert_eq!(note(&core, id), undelivered_note(10), "{leg}: and its discard is said");
        // The user's next line never reaches the reads.
        assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Held, "{leg}");
        assert!(!text(&out).contains("ls\r"), "{leg}: discarded, not written");
        assert_eq!(note(&core, id), undelivered_note(13), "{leg}: said (R14: the episode's total)");
        // No new injection is armed into it (no token registered either).
        let tokens = core.blocks.lock().get(&id).map(|s| s.tokens().1.len());
        core.arm_nesthook(id, "sudo su");
        assert_eq!(core.test_injection(id).map(|(s, _)| s), Some(serial), "{leg}: nothing supersedes it");
        assert_eq!(core.blocks.lock().get(&id).map(|s| s.tokens().1.len()), tokens, "{leg}: no token registered");
        // An upload's finisher writes nothing after it (terminator, held).
        let mut sink: Vec<u8> = Vec::new();
        assert!(!core.complete_upload_step_locked(id, "any-upload", &mut sink), "{leg}: the finisher is told to write nothing");
        assert!(sink.is_empty());
        // A reattach's held window releases nothing into it either.
        persist::test_install_held(&core, id, 3);
        persist::test_hold_replaying(&core, id, b"echo RW\r", Duration::ZERO);
        let epoch = persist::test_epoch(&core, id);
        assert!(core.persist_release_window(id, epoch, "test", true, None), "{leg}: premise: the window closed");
        assert!(!text(&out).contains("echo RW"), "{leg}: the held window is discarded, never typed into the reads");
        core.persist.lock().remove(&id);
        persist::PersistFile::delete(id);
        // While its endpoint is open, the pump keeps it.
        core.pump_nesthook();
        assert!(core.nesthook_quarantined(id), "{leg}: kept while its shell may be parked");
        // The outer shell's prompt: the nested world is gone.
        hook(&core, id, Some(3), "OUT", pre());
        core.pump_nesthook();
        assert!(core.test_injection(id).is_none(), "{leg}: lifted once the endpoint is known closed");
        assert_eq!(core.write_user_input(id, b"pwd\r", "test").expect("input"), Delivery::Written, "{leg}: input flows again");
        assert!(text(&out).ends_with("pwd\r"));
    }
}

/// B2-2 (Astra 9): a late payload whose guard fails AFTER its reader was
/// typed (its episode no longer the one it was armed for — consent
/// revoked, say) — R12 removed the entry and wrote nothing: a shell still
/// in front stayed parked in the reads, and the user's next lines became
/// its payload. Now its reads get their neutral completion (while its
/// endpoint is open), what it held is discarded and said, and the entry
/// ends. Leg `closed`: the endpoint is gone — nothing is written to it.
#[test]
fn a_parked_reader_whose_guard_failed_gets_its_neutral_completion() {
    for leg in ["open", "closed"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 5);
        add_journal(&core, id);
        if leg == "open" {
            core.nested_open.lock().insert(id);
        }
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        let alive = vec![Arc::new(crate::daemon::procinfo::ProcWatch::new(std::process::id()))];
        core.test_guarded_injection_holding(id, 5, "ssh u@h", "not-consented", alive, b"echo MARK\r");
        let out = capture_writes(&core, id);
        core.test_send_payload(id);
        let o = text(&out);
        let neutral: String = bootstrap::nested_injection_with("").payload_lines().iter().map(|l| format!("{l}\r")).collect();
        assert_eq!(o.contains(&neutral), leg == "open", "{leg}: the parked reads are completed exactly when their shell is still there ({o:?})");
        assert_eq!(o.matches("#pb:").count(), usize::from(leg == "open"), "{leg}: the late payload itself is never typed");
        assert!(!o.contains("echo MARK"), "{leg}: nor what was held");
        assert!(core.test_injection(id).is_none(), "{leg}: the entry ends");
        assert_eq!(note(&core, id), undelivered_note(10), "{leg}: the discard is said");
    }
}

/// B2-2 (Astra 9): the TERMINATOR. An upload's actual timeout (the persist
/// tick's overdue check) while a reader of the tab is quarantined (its
/// neutral completion failed part-way): the finisher writes NOTHING after
/// it — not its end line (whose `\r` the reads would take), not what it
/// held. R12 wrote the end line whatever the step's completion did.
/// Control: no quarantined reader — the end line goes out.
#[test]
fn an_upload_ending_after_a_quarantined_reader_writes_no_terminator() {
    for quarantined in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        let out = fail_once(&core, id, b"#pc:");
        if quarantined {
            core.test_injection_holding(id, 1, b"");
            core.cancel_nesthook(id, "test stand-down");
            assert!(core.nesthook_quarantined(id), "premise: quarantined");
        }
        let _tok = persist::test_start_upload(id, 3, "T1");
        persist::test_upload_overdue(id);
        core.pump_persist();
        assert!(!persist::test_upload_present(id), "premise: the upload ended");
        let o = text(&out);
        assert_eq!(o.contains(bootstrap::INBAND_END), !quarantined, "quarantined={quarantined}: the end line ({o:?})");
    }
}

// ─────────────── item 3: "no hooks here" ───────────────

/// B2-3 (Opus A R12-1): A SHELL WITHOUT HOOKS (ash, dash, busybox, a
/// container's sh). Its reader evaluates nothing and says so — Section A's
/// `hnote {"kind":"nohook"}` under the injection's own token. What waited
/// for the acknowledgement goes at once (the next pump tick, not after
/// INIT_TIMEOUT: R12 froze it for 10 s, then discarded it), in order after
/// the payload, and the injection stands down. Legs that are NOT this
/// injection's note (another token, an earlier spawn) release nothing.
#[test]
fn a_shell_without_hooks_releases_what_waited_for_it_at_once() {
    for leg in ["family", "decode", "other-token", "older-spawn"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let tok = core.test_ack_token(id).expect("premise: an injection");
        let out = held_then_payload(&core, id, b"echo MARK\r");
        assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Held, "{leg}: later input queues behind");
        match leg {
            "other-token" => nohook_note(&core, id, 3, "0123456789abcdef", "family"),
            "older-spawn" => nohook_note(&core, id, 2, &tok, "family"),
            why => nohook_note(&core, id, 3, &tok, why),
        }
        core.pump_nesthook();
        let o = text(&out);
        if matches!(leg, "family" | "decode") {
            let at = o.find("echo MARK\rls\r").expect("released at once, in order");
            assert!(at > o.find("#pe:").expect("the payload"), "after the payload");
            assert_eq!(core.nesthook_state(id), NestState::Absent, "{leg}: the injection stood down");
            assert_eq!(core.write_user_input(id, b"pwd\r", "test").expect("input"), Delivery::Written, "{leg}: input flows");
            assert!(text(&out).ends_with("pwd\r"));
            assert!(note(&core, id).is_empty(), "{leg}: nothing was lost");
        } else {
            assert!(!o.contains("echo MARK") && !o.contains("ls\r"), "{leg}: not this injection's note — nothing released");
            assert_eq!(waiting(&core, id), Some(AckWait::Hold), "{leg}: still waiting");
        }
    }
}

// ─────────────── item 4: no broadcast or log under the writer or the map ───────────────

/// B2-4 (Neon 1 F5): the user typing at the prompt before a late payload's
/// reader abandons it; its stand-down (`persist_payload_stopped`, which can
/// retire a runtime and broadcast a status) runs once the writer is
/// RELEASED. R12 ran it inside `nesthook_route_locked`, under the writer.
/// Paused at the stand-down: the writer and the map are free.
#[test]
fn a_late_payloads_stand_down_runs_after_the_writer_is_released() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    add_journal(&core, id);
    core.test_arm_guarded(id, 3);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("a writer");
    let (reached, go) = testpoint::pause_for("abandoned-after", id);
    let c = core.clone();
    let job = std::thread::spawn(move || c.write_user_input(id, b"x", "test").map_err(|e| e.to_string()));
    reached.recv_timeout(Duration::from_secs(60)).expect("the stand-down ran");
    let writer_free = writer.try_lock().is_some();
    let map_free = core.nesthooks.try_lock().is_some();
    let _ = go.send(());
    let r = join_within(job, 60, "the input path finished");
    assert!(writer_free, "the stand-down runs with no writer held");
    assert!(map_free, "nor the injection map");
    assert_eq!(r, Ok(Delivery::Written), "premise: the partial line abandoned the payload and was written");
    assert!(core.test_injection(id).is_none(), "premise: the late payload stood down");
}

/// B2-4 (Astra lock table): every line the injection logs is written with
/// NEITHER the terminal's writer NOR the `nesthooks` map held — through
/// input held in the reads, the payload, an overflow discard, the live
/// acknowledgement, its release and a stand-down's neutral completion.
#[test]
fn nothing_is_logged_under_the_writer_or_the_injection_map() {
    let core = test_core();
    let (id, id2, id3) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for i in [id, id2, id3] {
        ssh_tab(&core, i);
        core.test_enter_reads(i);
    }
    let tok = core.test_ack_token(id).expect("premise: an injection");
    let out = capture_writes(&core, id);
    let out2 = capture_writes(&core, id2);
    let out3 = capture_writes(&core, id3);
    let writers: Vec<_> = [id, id2, id3].iter().filter_map(|i| core.sessions.lock().get(i).map(|s| s.writer.clone())).collect();
    let c = core.clone();
    LOG_PROBE.with(|p| {
        *p.borrow_mut() = Some(Box::new(move || {
            let mut held = Vec::new();
            if writers.iter().any(|w| w.try_lock().is_none()) {
                held.push("writer");
            }
            if c.nesthooks.try_lock().is_none() {
                held.push("nesthooks");
            }
            held
        }))
    });
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), Delivery::Held);
    core.test_send_payload(id);
    assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), Delivery::Held);
    hook(&core, id, Some(3), &tok, init());
    core.pump_nesthook();
    assert_eq!(core.write_user_input(id2, &vec![b'a'; HOLD_CAP + 1], "test").expect("input"), Delivery::Written, "premise: an overflow in the reads flushes the payload");
    assert_eq!(core.write_user_input(id2, &vec![b'b'; HOLD_CAP], "test").expect("input"), Delivery::Held, "premise: and the next overflow is discarded");
    assert_eq!(core.write_user_input(id3, b"pwd\r", "test").expect("input"), Delivery::Held);
    core.cancel_nesthook(id3, "test stand-down");
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    for want in [
        "held until the payload is out",
        "nested hook payload written",
        "nested shell hooked",
        "acknowledged its payload",
        "DISCARDED with the hold",
        "got an empty payload",
        "stopped at depth 1",
    ] {
        assert!(seen.iter().any(|(m, _)| m.contains(want)), "premise: logged {want:?}: {seen:?}");
    }
    assert!(text(&out).contains("echo MARK\rls\r") && !text(&out2).is_empty() && text(&out3).contains("#pe:"), "premise: the paths ran");
    for (m, held) in &seen {
        assert!(held.is_empty(), "logged with {held:?} held: {m}");
    }
}

// ─────────────── B6 (agreed with r13-b): keystrokes, not bytes ───────────────

/// The undelivered count is in keystrokes: one per character, one per
/// escape sequence (an arrow key is one keystroke, not three).
#[test]
fn undelivered_input_is_counted_in_keystrokes() {
    assert_eq!(keystrokes(b"ls\r"), 3);
    assert_eq!(keystrokes(b"\x1b[A"), 1, "an arrow key");
    assert_eq!(keystrokes(b"\x1b[1;5C"), 1, "ctrl+right");
    assert_eq!(keystrokes(b"\x1bOP"), 1, "F1 (SS3)");
    assert_eq!(keystrokes(b"\x1bb"), 1, "alt+b");
    assert_eq!(keystrokes(b"\x1b"), 1, "a lone escape");
    assert_eq!(keystrokes("é€".as_bytes()), 2, "one per character");
    assert_eq!(keystrokes(b"\x1b[A\x1b[Bx"), 3);
    let id = Uuid::new_v4();
    note_undelivered(id, b"\x1b[A\x1b[B");
    assert_eq!(UNDELIVERED.lock().remove(&id).map(|v| v.iter().map(|p| p.keys).sum::<usize>()), Some(2));
}
