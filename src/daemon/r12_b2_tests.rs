//! Round 12, section B2: transport evidence, held-input release, uploads
//! and the nested-hook injection — production-path tests. Each forces its
//! interleaving with testpoints or an injected clock (never a sleep),
//! asserts its premise, and fails when the fix it pins is reverted (the
//! mutations are recorded in `scratchpad/r12-b2.md`).
//!
//! Real processes stand in for ssh.exe (R11's rig: a copy of `PING.EXE`
//! named `ssh.exe`, run as `ssh.exe -t <loopback>`, killed by its own
//! handle). A child of `persist`, as R11's tests.

use super::r11_b2_tests::{addr, holder_note, put_upload, pwsh_rig, text, upload_tab, FakeSsh};
use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, capture_writes, join_within, require_embedded_holders, test_core};
use crate::daemon::{blocks, nesthook, procinfo, testpoint, Core};

// ───────────────────────────── rig ─────────────────────────────

/// Pin terminal `id`'s episode clock at `at` (Unix ms).
fn episode_at(id: Uuid, at: u64) {
    TEST_EPISODE_NOW.lock().get_or_insert_with(HashMap::new).insert(id, at);
}

/// The sighting `pwsh_rig` stamped for terminal `id`'s episode.
fn sighting(core: &Core, id: Uuid) -> u64 {
    core.state.lock().terminal(id).and_then(|t| t.nested_chain.as_ref().map(|c| c.opened_ms)).expect("premise: an episode")
}

/// Terminal `id`'s status line now.
fn note(core: &Core, id: Uuid) -> String {
    core.state.lock().terminal(id).and_then(|t| t.persist.as_ref().map(|p| p.note.clone())).unwrap_or_default()
}

/// The four lines of a neutral completion (an empty payload), as typed.
fn neutral_lines() -> Vec<String> {
    bootstrap::nested_injection_with("").payload_lines().iter().map(|l| format!("{l}\r")).collect()
}

/// Where the neutral completion starts and ends in `out` (None: absent).
fn neutral_span(out: &str) -> Option<(usize, usize)> {
    let lines = neutral_lines();
    let all = lines.concat();
    out.find(&all).map(|at| (at, at + all.len()))
}

// ─────────────── item 1: evidence bound to the opener, never re-bound ───────────────

/// B2-1 (Astra 4), pure: the creation window sits on BOTH sides of the
/// opener's sighting (R11 had no upper bound: a same-argv ssh started any
/// time later was a candidate), and the binding is decided over the whole
/// window — a second, different candidate seen at any look is ambiguity;
/// a candidate seen and then gone stays the binding (dead: no evidence),
/// never handed to a survivor; a first look too late to know the hop's
/// own process had not already ended binds nothing; a final binding never
/// changes.
#[test]
fn an_episode_binding_is_decided_over_its_window_and_never_rebinds() {
    let want: Vec<String> = vec!["-t".into(), "h".into()];
    let since = 100_000u64;
    let row = |pid: u32, created: u64| SshRow { pid, ppid: 1, argv: Some(vec!["ssh.exe".into(), "-t".into(), "h".into()]), created_ms: Some(created) };
    assert_eq!(pick_episode_ssh(&[row(10, since + EPISODE_SSH_AFTER_MS + 1)], &want, since), SshPick::Pending, "created after the window: not this hop's");
    assert_eq!(pick_episode_ssh(&[row(10, since + EPISODE_SSH_AFTER_MS)], &want, since), SshPick::One(10, since + EPISODE_SSH_AFTER_MS));
    assert_eq!(
        pick_episode_ssh(&[row(10, since + 20), row(11, since + 60_000)], &want, since),
        SshPick::One(10, since + 20),
        "a same-argv ssh started a minute later is no rival"
    );
    use EpisodeBind::*;
    let open = since + 10;
    let closed = since + EPISODE_SSH_AFTER_MS + 1;
    let late = since + EPISODE_SSH_AFTER_MS + EPISODE_FIRST_LOOK_MS + 1;
    let a = SshPick::One(10, since - 5);
    let b = SshPick::One(11, since - 2_000);
    let seen_a = Watching(Some((10, since - 5)));
    for (state, first, pick, now, want, what) in [
        (Watching(None), true, a, open, seen_a, "seen in the open window: not evidence yet"),
        (seen_a, false, a, closed, Bound(10, since - 5), "the window closed on one: bound"),
        (seen_a, false, b, open, Ambiguous, "A seen, then (A ended) B alone: ambiguous, never B"),
        (Watching(Some((11, since - 2_000))), false, a, open, Ambiguous, "B seen, then A: ambiguous"),
        (seen_a, false, SshPick::Pending, closed, Bound(10, since - 5), "A seen, then gone by the close: still A (dead — no evidence)"),
        (Bound(10, since - 5), false, b, closed, Bound(10, since - 5), "final: a survivor never takes over"),
        (Ambiguous, false, a, closed, Ambiguous, "final"),
        (Unidentified, false, a, closed, Unidentified, "final"),
        (Watching(None), true, b, late, Unidentified, "a first look too late binds nothing, whatever it sees"),
        (Watching(None), true, a, closed, Bound(10, since - 5), "a timely first look after the close binds"),
        (Watching(None), false, SshPick::Pending, closed, Unidentified, "nothing seen by the close"),
        (Watching(None), true, SshPick::Ambiguous, open, Ambiguous, "two at once"),
    ] {
        assert_eq!(episode_bind_step(state, first, pick, now, since), want, "{what}");
    }
}

/// B2-1 (Astra 4): the foreground ssh VANISHES before an evidence taker
/// looks, and a background ssh with the same arguments, created inside the
/// window, survives it. R11 re-picked at every look: the survivor was the
/// only match and vouched — for the typed runtime's transport (the session
/// credential's gate) and a late payload. Legs:
///   * `pinned`: the census bound the foreground; it ended; the survivor
///     appeared — the binding stays the ended one: no evidence;
///   * `census`: the census saw the foreground in the open window (paused
///     at its look), then it ended and the survivor appeared — ambiguous;
///   * `late`: the foreground ended before ANY look, and the first look
///     came after the window: unidentified;
///   * control: the foreground alive — evidence.
#[test]
fn the_foreground_ssh_vanishing_before_the_lookup_hands_nothing_to_a_survivor() {
    for leg in ["pinned", "census", "late", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let opener = format!("ssh -t {}", addr(id, 1));
        let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
        pwsh_rig(&core, id, &opener, &["T1"]);
        consent_set(&host_key("ssh", &args), true);
        let since = sighting(&core, id);
        let root = Some(std::process::id());
        let mut fg = FakeSsh::spawn(&addr(id, 1));
        let mut survivor = None;
        match leg {
            "pinned" => {
                // The census: its first look, after the window closed.
                episode_at(id, since + EPISODE_SSH_AFTER_MS + 50);
                assert!(matches!(episode_ssh(id, root, &opener, since), SshPick::One(..)), "premise: the census bound the foreground");
                fg.end();
                survivor = Some(FakeSsh::spawn(&addr(id, 1)));
            }
            "census" => {
                episode_at(id, since + 10);
                let (at, go) = testpoint::pause_for("census-looked", id);
                core.arm_nesthook(id, &opener);
                at.recv_timeout(Duration::from_secs(10)).expect("premise: the census looked at the sighting");
                assert_eq!(test_episode_bind(id), Some(EpisodeBind::Watching(Some((fg.0.id(), procinfo::process_start_filetime(fg.0.id()).map(filetime_ms).unwrap_or(0))))), "premise: it saw the foreground");
                fg.end();
                survivor = Some(FakeSsh::spawn(&addr(id, 1)));
                episode_at(id, since + EPISODE_SSH_AFTER_MS + 50);
                go.send(()).expect("go");
            }
            "late" => {
                fg.end();
                survivor = Some(FakeSsh::spawn(&addr(id, 1)));
                episode_at(id, since + EPISODE_SSH_AFTER_MS + EPISODE_FIRST_LOOK_MS + 100);
            }
            _ => episode_at(id, since + EPISODE_SSH_AFTER_MS + 50),
        }
        let ev = core.typed_transport_evidence(id, 5);
        let live = leg == "control";
        assert_eq!(ev.proves(Some(5)), live, "{leg}: the typed transport ({ev:?})");
        if leg != "pinned" {
            assert_eq!(matches!(ev, nesthook::Evidence::Unknown), !live, "{leg}: no binding is Unknown — it never authorizes ({ev:?})");
        }
        assert_eq!(core.test_send_guarded_payload(id, &opener, b""), live, "{leg}: a late payload's guard");
        drop(survivor);
        core.remove_nesthook(id, None);
    }
}

/// B2-1 (Astra 4): the census is the episode's FIRST look and it is taken at
/// the opener's sighting (`arm_nesthook`), whatever the injection's own
/// verdict — so a same-argv ssh started BEFORE the foreground and alive at
/// the sighting is seen beside it (ambiguous), even if the foreground has
/// ended by the time anything needs the evidence.
#[test]
fn the_census_at_the_sighting_sees_every_candidate_of_the_window() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = format!("ssh -t {}", addr(id, 1));
    pwsh_rig(&core, id, &opener, &["T1"]);
    let since = sighting(&core, id);
    let _early = FakeSsh::spawn(&addr(id, 1));
    let mut fg = FakeSsh::spawn(&addr(id, 1));
    episode_at(id, since + 10);
    let reached = testpoint::arm_for("census-looked", id);
    core.arm_nesthook(id, &opener);
    reached.recv_timeout(Duration::from_secs(10)).expect("the census looked at the sighting");
    fg.end();
    episode_at(id, since + EPISODE_SSH_AFTER_MS + 50);
    let ev = core.typed_transport_evidence(id, 5);
    assert!(matches!(ev, nesthook::Evidence::Unknown), "two candidates in the window: ambiguous, for good ({ev:?})");
    core.remove_nesthook(id, None);
}

/// B2-1 (Astra 4): THE READER EXITS. A `sudo su` in a Pulse ssh tab (the
/// tab's spawn is all the evidence there is): input held in the reads is
/// NOT released by writing the payload — a parent shell takes the tagged
/// no-op lines just as well after the nested shell exited (R11 released
/// "after its own payload"). It waits for the injected shell's own `init`:
///   * the reader exited (its shell retired, no `init`): discarded, and
///     said on the tab;
///   * control: the `init` came back — delivered, after the payload.
#[test]
fn input_held_in_the_reads_waits_for_the_injected_shells_acknowledgement() {
    for acked in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
        core.arm_nesthook(id, "sudo su");
        let ev = core.test_injection_evidence(id).expect("premise: armed");
        assert!(matches!(ev, nesthook::Evidence::Spawn(3)), "premise: the spawn is the evidence ({ev:?})");
        core.test_enter_reads(id);
        let written = capture_writes(&core, id);
        assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), nesthook::Delivery::Held, "premise: held in the reads");
        core.test_send_payload(id);
        let after_payload = text(&written);
        assert!(neutral_span(&after_payload).is_none() && after_payload.contains("#pb:"), "premise: the payload went out: {after_payload:?}");
        assert!(!after_payload.contains("echo MARK"), "acked={acked}: the payload alone never releases it");
        // Typed after the payload, while the bytes wait: queued behind them.
        assert_eq!(core.write_user_input(id, b"ls\r", "test").expect("input"), nesthook::Delivery::Held, "acked={acked}: later input never overtakes");
        if acked {
            core.test_ack_init(id);
            core.test_release_acknowledged(id);
            let out = text(&written);
            let mark = out.find("echo MARK\rls\r").expect("delivered, in order, once acknowledged");
            assert!(mark > out.find("#pe:").expect("the payload"), "after the payload");
            assert!(note(&core, id).is_empty(), "nothing to say");
        } else {
            // The nested shell exited: its parent's prompt retires it.
            core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
            core.cancel_nesthook(id, "the nested shell never reported its hooks");
            assert!(!text(&written).contains("echo MARK"), "never typed into the parent shell");
            assert!(!text(&written).contains("ls\r"), "nor what followed it");
            assert_eq!(note(&core, id), nesthook::undelivered_note(13), "said on the tab");
        }
    }
}

// ─────────────── item 2: an upload's parked reader ───────────────

/// A typed pwsh tab whose episode's own ssh is bound (a stand-in, running),
/// `T1` in front, consent given, and an upload `tok` of spawn 5 in `phase`
/// whose step's reader is TYPED (the shell parked in its reads) — the
/// upload overdue (started past `INBAND_MAX`). Returns the stand-in.
fn parked_upload(core: &Arc<Core>, id: Uuid, tok: &str, phase: UpPhase) -> FakeSsh {
    let opener = format!("ssh -t {}", addr(id, 1));
    let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
    require_embedded_holders(&args);
    pwsh_rig(core, id, &opener, &["T1"]);
    consent_set(&host_key("ssh", &args), true);
    let fg = FakeSsh::spawn(&addr(id, 1));
    let watch = Arc::new(procinfo::ProcWatch::new(fg.0.id()));
    put_upload(id, 5, tok, &opener, phase, b"", vec![watch]);
    let script = if matches!(phase, UpPhase::Arch) { bootstrap::inband_arch_script(tok) } else { "true".to_string() };
    core.inband_inject(id, 1, &script, "T1".into());
    assert!(core.test_injection_is_step(id), "premise: the step is armed (its guard bound the episode's ssh)");
    core.test_enter_reads(id);
    if let Some(u) = uploads().get_mut(&id) {
        u.started = Instant::now().checked_sub(INBAND_MAX + Duration::from_secs(1)).expect("an instant 151 s ago");
    }
    fg
}

/// B2-2 (Astra 5): an upload's ACTUAL timeout (the persist tick's overdue
/// check) while its step's reader is typed — in `Arch` (input held by the
/// injection) and in `Ready` (input held by the upload). The parked reads
/// get a neutral completion FIRST, in the finisher's writer hold; what the
/// user typed follows it (R11: the held bytes went into the reads as
/// payload lines, and the entry was removed — the shell stayed parked).
#[test]
fn an_upload_timeout_completes_its_parked_reader_before_anything_else() {
    for phase in [UpPhase::Arch, UpPhase::Ready("x86_64")] {
        let core = test_core();
        let id = Uuid::new_v4();
        let _fg = parked_upload(&core, id, "kkkkkkkkkkkkkkkk", phase);
        let written = capture_writes(&core, id);
        assert_eq!(core.write_user_input(id, b"echo MARK\r", "test").expect("input"), nesthook::Delivery::Held, "premise: held");
        core.pump_persist();
        assert!(!test_upload_present(id), "premise: the timeout ended the upload");
        let out = text(&written);
        let (start, end) = neutral_span(&out).unwrap_or_else(|| panic!("{phase:?}: the parked reads got their neutral completion: {out:?}"));
        assert_eq!(start, 0, "{phase:?}: nothing reaches the reads before it: {out:?}");
        let mark = out.find("echo MARK").unwrap_or_else(|| panic!("{phase:?}: the user's input (the hop's own ssh vouches): {out:?}"));
        assert!(mark >= end, "{phase:?}: the user's input follows the completion: {out:?}");
        if matches!(phase, UpPhase::Ready(_)) {
            // The upload script may already be reading for its stream: its
            // end line releases that read too, before the user's input.
            let end_line = out.find(bootstrap::INBAND_END).unwrap_or_else(|| panic!("Ready: the end line: {out:?}"));
            assert!(end_line >= end && end_line < mark, "Ready: completion, end line, then input: {out:?}");
        }
        assert!(core.test_injection(id).is_none(), "{phase:?}: the step is gone");
    }
}

/// B2-2 (Astra 5): the interval BEFORE the step's removal — the upload is
/// already gone from the table (paused right there, in the finisher) while
/// the user types. That input never lands in the parked reads: the reads
/// are completed first, and the input reaches the shell after.
#[test]
fn input_typed_while_an_upload_ends_lands_after_the_neutral_completion() {
    let core = test_core();
    let id = Uuid::new_v4();
    let _fg = parked_upload(&core, id, "llllllllllllllll", UpPhase::Arch);
    let written = capture_writes(&core, id);
    let (at, go) = testpoint::pause_for("finish-upload-removed", id);
    let c2 = core.clone();
    let timer = std::thread::spawn(move || c2.pump_persist());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the finisher removed the upload");
    assert!(!test_upload_present(id), "premise: inside the interval");
    let typing = testpoint::arm_for("input-writer", id);
    let c3 = core.clone();
    let typist = std::thread::spawn(move || c3.write_user_input(id, b"echo LATE\r", "test").expect("input"));
    typing.recv_timeout(Duration::from_secs(10)).expect("premise: the input reached the writer inside the interval");
    go.send(()).expect("go");
    join_within(timer, 10, "the timeout");
    join_within(typist, 10, "the input");
    let out = text(&written);
    let (start, end) = neutral_span(&out).unwrap_or_else(|| panic!("the reads were completed: {out:?}"));
    assert_eq!(start, 0, "first: {out:?}");
    let late = out.find("echo LATE").unwrap_or_else(|| panic!("the input reached the shell: {out:?}"));
    assert!(late >= end, "after the completion: {out:?}");
}

/// R14 (integration, test isolation): the upload table is process-wide and
/// every test runs its own `Core` in parallel. Another test's core — which
/// runs no session for this terminal — must never finish this core's
/// backdated upload: it removed it with nothing written, so the timeout
/// tests above timed out at their premise ("the finisher removed the
/// upload") under parallel load. Control: this core's own timer does.
#[test]
fn another_cores_timer_never_finishes_this_cores_upload() {
    let core = test_core();
    let id = Uuid::new_v4();
    let _fg = parked_upload(&core, id, "nnnnnnnnnnnnnnnn", UpPhase::Arch);
    let other = test_core();
    assert!(!other.io_candidates().contains(&id), "another core's io dispatch gives this core's upload no lane");
    other.pump_persist();
    assert!(test_upload_present(id), "another core left this core's overdue upload alone");
    assert!(core.io_candidates().contains(&id), "control: this core's dispatch does");
    core.pump_persist();
    assert!(!test_upload_present(id), "control: this core's own timer ends it");
}

/// B2-2 (Astra 5): an installer whose upload EXPIRES between the step's
/// check and its supersede removes nothing (the check and the removal are
/// one map hold — R11 checked, then removed: the successor's injection went,
/// and with it what it held).
#[test]
fn an_expired_installer_never_removes_a_successor() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = upload_tab(&core, id);
    put_upload(id, 5, "mmmmmmmmmmmmmmmm", &opener, UpPhase::Arch, b"", Vec::new());
    core.test_injection_holding(id, 1, b"succ\r");
    let (serial, _) = core.test_injection(id).expect("premise: a successor in flight");
    // Paused where the supersede's removal begins: its precondition must be
    // judged AFTER this point, in the removal's own map hold.
    let (at, go) = testpoint::pause_for("remove-judging", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_inject(id, 1, "true", "T1".into()));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the installer passed its callback's check");
    test_end_upload(id);
    go.send(()).expect("go");
    join_within(job, 10, "the step");
    assert_eq!(core.test_injection(id), Some((serial, b"succ\r".to_vec())), "the successor and what it holds stay");
}

// ─────────────── item 3: the proof clock starts at ingest ───────────────

/// B2-3 (Astra medium): an upload reply's proof counts from the moment the
/// reply was OBSERVED at ingest. A continuation delayed past `PROOF_TTL`
/// after the observation (paused at `note-checked`, the proof clock moved
/// on) proves nothing: with no process evidence, the held input is
/// discarded (R11 started the clock inside the finisher: a fresh two
/// seconds for an old reply). Control: no delay — delivered on the proof.
#[test]
fn an_upload_reply_proves_nothing_once_it_is_older_than_its_ttl() {
    for delayed in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        put_upload(id, 7, "nnnnnnnnnnnnnnnn", "ssh u@h", UpPhase::Sending("x86_64"), b"rm -rf build\r", Vec::new());
        let out = capture_writes(&core, id);
        let (at, go) = testpoint::pause_for("note-checked", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_note(&c2, id, 7, "nnnnnnnnnnnnnnnn", r#"{"kind":"up","text":"bad"}"#));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the reply was observed and checked");
        if delayed {
            TEST_PROOF_SKEW.lock().get_or_insert_with(HashMap::new).insert(id, PROOF_TTL + Duration::from_secs(1));
        }
        go.send(()).expect("go");
        join_within(job, 10, "the reply's finish");
        if let Some(m) = TEST_PROOF_SKEW.lock().as_mut() {
            m.remove(&id);
        }
        let last = test_last_finish(id).expect("premise: the reply ended the upload");
        assert_eq!((last.0, last.1), (UpOwner::Owns, 13), "premise: its shell in front, holding the bytes");
        assert_eq!(last.2, !delayed, "delayed={delayed}: the proof's age counts from the observation");
        assert_eq!(text(&out).contains("rm -rf build"), !delayed);
    }
}

/// B2-3 (Astra medium): the input held during an injection and written
/// right after its payload is reported by the write's REAL outcome — a
/// failed write is never logged as delivered, and it is said on the tab.
/// Control: a writer that takes the bytes.
#[test]
fn input_written_after_a_payload_is_reported_by_its_real_outcome() {
    struct FailOn(&'static [u8]);
    impl std::io::Write for FailOn {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if b.windows(self.0.len()).any(|w| w == self.0) {
                Err(std::io::Error::other("injected: the PTY is gone"))
            } else {
                Ok(b.len())
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    for fail in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        pwsh_rig(&core, id, &format!("ssh -t {}", addr(id, 1)), &["T1"]);
        // The hop's own ssh, running (a watch on this process).
        core.test_injection_holding(id, 1, b"MARK\r");
        let out = if fail {
            if let Some(s) = core.sessions.lock().get_mut(&id) {
                s.writer = Arc::new(Mutex::new(Box::new(FailOn(b"MARK"))));
            }
            None
        } else {
            Some(capture_writes(&core, id))
        };
        core.test_send_payload(id);
        assert_eq!(nesthook::TEST_PAYLOAD_HELD_WRITTEN.lock().get(&id).copied(), Some(!fail), "fail={fail}: premise: the held bytes were written after the payload");
        if fail {
            assert_eq!(note(&core, id), nesthook::undelivered_note_for(5, nesthook::reason::WRITE_FAILED), "a failed write is said, never counted as delivered (R16: as a failed write)");
        } else {
            assert!(out.is_some_and(|o| text(&o).contains("MARK\r")), "control: delivered");
            assert!(note(&core, id).is_empty(), "control: nothing to say");
        }
    }
}

// ─────────────── item 4: discards and unidentified ssh are said ───────────────

/// B2-4 (Opus A N4), pure: the undelivered-keystrokes line keeps any other
/// status the tab carries, and replaces an older count instead of piling up.
#[test]
fn the_undelivered_line_keeps_the_rest_of_the_status() {
    assert_eq!(nesthook::with_undelivered("", 3), nesthook::undelivered_note(3));
    let other = "not persistent: the session holder could not be started";
    assert_eq!(nesthook::with_undelivered(other, 1), format!("{other} · {}", nesthook::undelivered_note(1)));
    let twice = nesthook::with_undelivered(&nesthook::with_undelivered(other, 1), 7);
    assert_eq!(twice, format!("{other} · {}", nesthook::undelivered_note(7)));
    assert!(nesthook::undelivered_note(1).starts_with("1 keystroke typed during setup was not delivered"));
    assert!(nesthook::undelivered_note(13).starts_with("13 keystrokes typed during setup were not delivered"));
}

/// B2-4 (Opus A N4): every discard of typed bytes is SAID on the tab's
/// status line (the existing hover note), not only logged:
///   * an injection's held input on ambiguous evidence (two same-argv ssh);
///   * a persist release that is not confirmed (the connect window timed out);
///   * an upload ended holding input it cannot release.
#[test]
fn every_discard_of_typed_input_is_said_on_the_tab() {
    // Ambiguous evidence.
    {
        let core = test_core();
        let id = Uuid::new_v4();
        let opener = format!("ssh -t {}", addr(id, 1));
        pwsh_rig(&core, id, &opener, &[]);
        let _fg = FakeSsh::spawn(&addr(id, 1));
        let _twin = FakeSsh::spawn(&addr(id, 1));
        core.arm_nesthook(id, &opener);
        core.test_resolve_evidence(id);
        assert!(matches!(core.test_injection_evidence(id), Some(nesthook::Evidence::Unknown)), "premise: ambiguous");
        core.test_enter_reads(id);
        assert_eq!(core.write_user_input(id, b"rm -rf build\r", "test").expect("input"), nesthook::Delivery::Held, "premise: held");
        core.cancel_nesthook(id, "test stand-down");
        assert_eq!(note(&core, id), nesthook::undelivered_note(13), "ambiguous evidence");
    }
    // A release that is not confirmed.
    {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        test_install_held(&core, id, 7);
        test_hold_connecting(&core, id, b"ls\r");
        let _out = capture_writes(&core, id);
        assert!(core.persist_release_window(id, test_epoch(&core, id), "the connection took too long", false, None), "premise: the window closed");
        assert_eq!(TEST_RELEASE_DISCARDED.lock().as_ref().and_then(|m| m.get(&id).copied()), Some(3), "premise: discarded");
        assert_eq!(note(&core, id), nesthook::undelivered_note(3), "an unconfirmed release");
        PersistFile::delete(id);
    }
    // An upload ended holding input with nothing to release it on.
    {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        put_upload(id, 7, "oooooooooooooooo", "ssh u@h", UpPhase::Sending("x86_64"), b"rm -rf build\r", Vec::new());
        let _out = capture_writes(&core, id);
        core.inband_finish(id, "oooooooooooooooo", "the upload took too long", true, true);
        let last = test_last_finish(id).expect("premise: ended");
        assert_eq!((last.1, last.2), (13, false), "premise: discarded");
        assert!(note(&core, id).ends_with(&nesthook::undelivered_note(13)), "an upload's held input: {:?}", note(&core, id));
    }
}

/// B2-4 (Opus A N4): a typed ssh whose own ssh.exe cannot be identified
/// (two with its arguments since it opened) is never promoted — and the
/// tab says why (R11: silently never persistent).
#[test]
fn an_unidentified_ssh_says_why_it_is_not_persistent() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = format!("ssh -t {}", addr(id, 1));
    let args: Vec<String> = vec!["-t".into(), addr(id, 1)];
    pwsh_rig(&core, id, &opener, &["T1"]);
    consent_set(&host_key("ssh", &args), true);
    let _fg = FakeSsh::spawn(&addr(id, 1));
    let _twin = FakeSsh::spawn(&addr(id, 1));
    assert!(!core.test_send_guarded_payload(id, &opener, b""), "premise: no late payload armed");
    assert_eq!(note(&core, id), UNIDENTIFIED_SSH_NOTE, "the tab says why");
    // The in-band upload is not started on it either (R11 started it with
    // no process evidence — judged by the shell token alone), and says so.
    core.persist_status(id, |s| s.note.clear());
    require_embedded_holders(&args);
    let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
    core.inband_start(ep);
    assert!(!test_upload_present(id), "no upload on an unidentified transport");
    assert_eq!(note(&core, id), UNIDENTIFIED_SSH_NOTE, "the tab says why");
}
