//! Round 11, section CD: lifecycle and reconnect (C), verification and
//! history (D), through the production paths. A child of `lockorder_tests`,
//! whose fixtures it shares (the core, sessions over real pseudoconsoles,
//! the held-terminal and markless-reattach fixtures). Every interleaving is
//! forced with a testpoint barrier; every wait is bounded and waits for an
//! EVENT, never a sleep standing in for one.

use super::*;

const T: Duration = Duration::from_secs(20);

fn hook_of(core: &Core, id: Uuid, gen: u64, token: &str, verb: blocks::HookVerb) {
    core.on_block_event_of(id, Some(gen), 10, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn recs_of(core: &Core, id: Uuid) -> Vec<crate::state::BlockRec> {
    core.blocks.lock().get(&id).map(|s| s.recs.clone()).unwrap_or_default()
}

fn open_of(core: &Core, id: Uuid) -> Option<usize> {
    core.blocks.lock().get(&id).and_then(|s| s.open)
}

fn status_of(core: &Core, id: Uuid) -> (TermStatus, bool) {
    core.state.lock().terminal(id).map(|t| (t.status, t.asleep)).expect("terminal")
}

/// A Dead local terminal whose every spawn is `cmd.exe /d <args>`.
fn cmd_terminal(core: &Core, id: Uuid, args: &[&str]) {
    add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = std::iter::once("/d").chain(args.iter().copied()).map(String::from).collect();
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
}

/// End the spawn running now (by its own process handle) and wait until
/// its exit was finalized.
fn end_running(core: &Arc<Core>, id: Uuid) {
    let killer = core.sessions.lock().get(&id).map(|s| s.killer.clone_killer());
    if let Some(mut k) = killer {
        let done = testpoint::arm_for("on-exit-done", id);
        core.mark_expected_exit(id);
        let _ = k.kill();
        done.recv_timeout(T).expect("the killed spawn's exit was finalized");
    }
}

// ───────────────────────────── C: reconnect ─────────────────────────────

/// C-1 (Astra 7, Neon 2 N10-2): the pump ADOPTS a terminal restored while
/// its ladder waited. Held between looking the running spawn up and binding
/// the rung to it, that spawn exits. Its exit must still judge (advance)
/// the rung: the lookup and the bind are one `sessions` hold, which the
/// exit's own removal of the session is ordered against. R10 dropped the
/// lock in between: the exit found the rung unbound (Untouched), the pump
/// then bound the dead spawn — no exit left to advance it, and the hook
/// window later stopped the ladder on a Dead terminal.
#[test]
fn an_adoption_never_binds_a_spawn_that_already_exited() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 5);
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    reconnect::test_wait_due(&core, id);
    let (at, go) = testpoint::pause_for("reconnect-adopt", id);
    let c2 = core.clone();
    let pump = std::thread::spawn(move || c2.pump_reconnects());
    at.recv_timeout(T).expect("premise: the pump looked the running spawn up and is about to bind it");
    let claimed = testpoint::arm_for("exit-claimed", id);
    let c3 = core.clone();
    let exit = std::thread::spawn(move || c3.on_exit(id, 5, Some(255)));
    claimed.recv_timeout(T).expect("premise: the adopted spawn's exit is being finalized");
    if core.sessions.try_lock().is_some() {
        // Nothing orders the exit against the bind: it runs to the end
        // inside the gap (the R10 ordering).
        join_within(exit, 20, "the exit");
        go.send(()).expect("go");
    } else {
        // The pump holds `sessions` across lookup and bind: the exit's
        // removal waits for it.
        go.send(()).expect("go");
        join_within(exit, 20, "the exit");
    }
    join_within(pump, 20, "the pump");
    assert!(
        reconnect::test_waiting(&core, id),
        "the adopted spawn's own exit advanced the rung — never left watching a spawn that is gone: {:?} bound {:?}",
        reconnect::test_rung(&core, id),
        reconnect::test_bound(&core, id)
    );
}

/// C-2 (Astra 7): a ladder attempt's launch, queued past its spawn, finds
/// its reservation revoked before publication — (a) the user put the
/// terminal to sleep (the flag, then the ladder cancelled), (b) the user
/// cancelled the ladder. Nothing is published and a sleeping terminal is
/// never woken. R10 published Running, cleared `asleep`, then ignored the
/// failed bind.
#[test]
fn a_revoked_queued_launch_never_publishes_or_wakes() {
    for slept in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        cmd_terminal(&core, id, &["/c", "exit 7"]);
        let rung = reconnect::test_watch(&core, id);
        let (spawned, go) = testpoint::pause_for("launch-spawned", id);
        let done = testpoint::arm_for("probe-launch-done", id);
        core.probe_aware_launch(id, Some(rung));
        spawned.recv_timeout(T).expect("premise: the attempt's process exists, not yet published");
        if slept {
            if let Some(t) = core.state.lock().terminal_mut(id) {
                t.asleep = true;
            }
        }
        assert!(core.cancel_reconnect(id), "premise: the reservation is revoked");
        go.send(()).expect("go");
        done.recv_timeout(T).expect("the launch finished");
        assert!(
            !testpoint::trace_for(id).contains(&"publish"),
            "slept={slept}: a revoked attempt is never published"
        );
        assert_eq!(status_of(&core, id), (TermStatus::Dead, slept), "slept={slept}: still Dead, and a sleeping terminal stays asleep");
        assert!(!core.reconnects.lock().contains_key(&id), "slept={slept}: no ladder resurrected");
    }
}

/// C-2 (Astra 7): a queued launch whose reservation was revoked while it
/// waited for admission spawns nothing at all.
#[test]
fn a_revoked_reservation_is_dropped_at_admission() {
    let core = test_core();
    let id = Uuid::new_v4();
    cmd_terminal(&core, id, &["/c", "exit 7"]);
    let rung = reconnect::test_watch(&core, id);
    let (claimed, go) = testpoint::pause_for("launch-claimed", id);
    let c2 = core.clone();
    let launch = std::thread::spawn(move || c2.launch_with(id, Some(rung), true));
    claimed.recv_timeout(T).expect("premise: the attempt's launch is queued");
    assert!(core.cancel_reconnect(id), "premise: the ladder was cancelled meanwhile");
    go.send(()).expect("go");
    assert_eq!(join_within(launch, 20, "the launch"), LaunchOutcome::NotLaunched);
    assert!(!testpoint::trace_for(id).contains(&"launch-spawned"), "no process was started for a cancelled rung");
}

/// C-2 (Astra 7): the hook window starts when the attempt's spawn is
/// BOUND. An attempt whose launch was queued for most of a window (a
/// retirement, a probe) is not stopped as "interactive auth?" the moment
/// its shell exists. R10 ran the window from the pump's fire.
#[test]
fn the_hook_window_starts_when_the_spawn_is_bound() {
    let core = test_core();
    let id = Uuid::new_v4();
    cmd_terminal(&core, id, &["/k"]);
    let rung = reconnect::test_watch(&core, id);
    reconnect::test_backdate(&core, id, reconnect::RECONNECT_HOOK_WINDOW + Duration::from_secs(1));
    assert_eq!(core.launch_with(id, Some(rung), true), LaunchOutcome::Spawned, "premise: the attempt spawned");
    let gen = core.sessions.lock().get(&id).map(|s| s.gen).expect("the spawn runs");
    assert_eq!(reconnect::test_bound(&core, id), Some(gen), "premise: bound to its rung");
    core.pump_reconnects();
    assert_eq!(reconnect::test_rung(&core, id), Some((1, true)), "the just-bound attempt still waits for its hooks");
    end_running(&core, id);
}

/// C-2 (Astra 7): a fired rung whose launch is still queued (no spawn
/// bound) is a RESERVATION, not an attempt sitting at an auth prompt — the
/// hook window does not stop it. Only a reservation no launch ever reported
/// back on (its worker died) is re-queued, at the same rung, after the
/// reservation bound.
#[test]
fn a_queued_reservation_is_never_stopped_as_an_auth_wall() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.status = TermStatus::Dead;
    }
    reconnect::test_watch(&core, id);
    reconnect::test_backdate(&core, id, reconnect::RECONNECT_HOOK_WINDOW + Duration::from_secs(1));
    core.pump_reconnects();
    assert_eq!(reconnect::test_rung(&core, id), Some((1, true)), "a queued launch's reservation outlives the hook window");
    reconnect::test_backdate(&core, id, Duration::from_secs(121));
    core.pump_reconnects();
    assert!(reconnect::test_waiting(&core, id), "an unreported reservation goes back to waiting — the ladder stays in charge");
    assert_eq!(reconnect::test_rung(&core, id), Some((0, false)), "at the same rung");
}

/// C-3 (Opus A low 1): a rung whose launch launched nothing because the
/// terminal had been restored meanwhile ADOPTS the spawn running now —
/// that spawn's exit then advances it. R10 left the rung watching and
/// unbound: judged by nobody's exit.
#[test]
fn a_rung_that_found_its_terminal_running_adopts_it() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 5);
    let rung = reconnect::test_watch(&core, id);
    let done = testpoint::arm_for("probe-launch-done", id);
    core.probe_aware_launch(id, Some(rung));
    done.recv_timeout(T).expect("the launch found the terminal running");
    assert_eq!(reconnect::test_bound(&core, id), Some(5), "the running spawn is the attempt");
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    core.on_exit(id, 5, Some(255));
    assert!(reconnect::test_waiting(&core, id), "its exit advanced the rung");
}

/// C-4 (Astra 8): the reconnect qualification is witnessed per INGEST
/// GENERATION. Spawn A (gen 3) hooked and verified the store; a HELD spawn B
/// (gen 4) keeps that store (its rotation is staged) and dies with 255
/// before authenticating anything — no automatic reconnect: the earlier
/// connection's hooks say nothing about B's link. Control: B's own hook.
#[test]
fn a_held_attempt_never_qualifies_on_its_predecessors_hooks() {
    for b_hooked in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        let drain = session::exit_drain(id).expect("session");
        session::drain_settle(&drain, true);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).rotate("TOKA".into());
        hook_of(&core, id, 3, "TOKA", pre_n("/", 1));
        core.persist_install(id, 0, persist::test_plan(id), 0);
        core.persist_after_spawn(id, 4, None, Vec::new());
        if b_hooked {
            hook_of(&core, id, 4, "TOKA", pre_n("/", 2));
        }
        assert!(core.blocks.lock().get(&id).is_some_and(|s| s.any_verified()), "premise: the kept store is verified (by A)");
        assert!(!core.persist_attached_spawn(id, 4), "premise: B never attached");
        core.on_exit(id, 4, Some(255));
        assert_eq!(
            core.reconnects.lock().contains_key(&id),
            b_hooked,
            "b_hooked={b_hooked}: only B's own hook qualifies B's link"
        );
        persist::PersistFile::delete(id);
    }
}

/// C-5 (Opus A low 4, C3 × R-C1): the user's MANUAL ladder succeeded
/// through spawn 3 (its hook resolved it); spawn 3 then dies. The new
/// supervision its death starts is the user's kind — manual — not an
/// automatic one.
#[test]
fn a_manual_ladders_success_dies_into_a_manual_ladder() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    add_journal(&core, id);
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).rotate("OUT".into());
    reconnect::test_manual_bound(&core, id, 3);
    hook_of(&core, id, 3, "OUT", pre_n("/", 1));
    assert!(!core.reconnects.lock().contains_key(&id), "premise: spawn 3's hook resolved the manual ladder");
    core.on_exit(id, 3, Some(255));
    assert_eq!(reconnect::test_manual(&core, id), Some(true), "its death continues the user's (manual) ladder");
}

// ───────────────────────────── C: locks ─────────────────────────────

/// A killer that records whether `sessions` was held when it was called.
struct ProbeKill {
    core: std::sync::Weak<Core>,
    held: Arc<AtomicBool>,
    called: Arc<AtomicBool>,
}

impl std::fmt::Debug for ProbeKill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeKill")
    }
}

impl portable_pty::ChildKiller for ProbeKill {
    fn kill(&mut self) -> std::io::Result<()> {
        if let Some(core) = self.core.upgrade() {
            self.held.store(core.sessions.try_lock().is_none(), Ordering::SeqCst);
        }
        self.called.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(ProbeKill { core: self.core.clone(), held: self.held.clone(), called: self.called.clone() })
    }
}

/// C-6 (Astra lock table): a sleep signals its targets with no lock held —
/// `sessions` is free while `kill()` (TerminateProcess) runs. R10 killed
/// every target inside the global `sessions` hold.
#[test]
fn a_sleep_never_kills_inside_the_sessions_lock() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    let (held, called) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.killer = Box::new(ProbeKill { core: Arc::downgrade(&core), held: held.clone(), called: called.clone() });
    }
    core.sleep_terminals(&[id]);
    assert!(called.load(Ordering::SeqCst), "premise: the sleep killed its target");
    assert!(!held.load(Ordering::SeqCst), "the kill ran with `sessions` released");
    assert!(core.expected_exits.lock().contains(&id), "its end is stamped deliberate");
}

/// C-7 (Astra lock table, `on_exit` order): an exit report repeated after
/// its generation was finalized does nothing — not even the typed lane's
/// teardown. R10 ran that teardown before claiming the exit: a repeated
/// report landing while a successor's launch had no session in the map yet
/// cleared the SUCCESSOR's kill phase and pending promotion by id.
#[test]
fn a_repeated_exit_report_never_tears_down_a_successors_typed_lane() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    core.on_exit(id, 3, Some(1));
    // The successor (gen 4) began its typed lane; its session is not in
    // the map yet.
    persist::test_begin_kill_phase(id, 4);
    assert_eq!(persist::test_kill_phase_state(id), (true, true), "premise");
    core.on_exit(id, 3, Some(1));
    assert_eq!(persist::test_kill_phase_state(id), (true, true), "the successor's kill phase and promotion stand");
    core.persist_payload_stopped(id);
}

/// C-8 (Astra lock table): an asleep terminal's attach reads its freeze
/// frame BEFORE it takes the journal lock (an unrelated file). Held at the
/// journal lock, the frame file is removed: the replay still carries the
/// frame it read first. (R10 read it under `Journal`: here, nothing.)
#[test]
fn an_asleep_attach_reads_its_frame_before_the_journal_lock() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.status = TermStatus::Dead;
        t.asleep = true;
    }
    add_journal(&core, id);
    std::fs::create_dir_all(crate::state::journals_dir()).expect("journals dir");
    frame::write(id, 80, 24, true, b"FROZEN-FRAME-R11").expect("frame");
    let (tx, rx) = sync_channel::<Arc<[u8]>>(256);
    let client = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto: crate::protocol::PROTO });
    let (held, go) = testpoint::pause_for("attach-journal-held", id);
    let c2 = core.clone();
    let attach = std::thread::spawn(move || c2.handle_message(&client, C2D::Attach { id, cols: 0, rows: 0 }));
    held.recv_timeout(T).expect("premise: the attach holds the journal lock");
    frame::remove(id);
    go.send(()).expect("go");
    join_within(attach, 20, "the attach");
    let replay = rx.try_iter().find_map(|f| match read_frame::<_, D2C>(&mut &f[..]) {
        Ok(D2C::Replay { bytes, .. }) => Some(bytes),
        _ => None,
    });
    let replay = replay.expect("a replay was sent");
    assert!(replay.windows(5).any(|w| w == b"hello"), "premise: the dead terminal's journal was serialized");
    assert!(
        replay.windows(16).any(|w| w == b"FROZEN-FRAME-R11"),
        "the frame was read before the journal lock was taken"
    );
}

/// C-9 (Astra lock table): a legacy client's resync after a launch reads
/// the journal tail with the mirror (`Session.term`) RELEASED — held at
/// the read, the mirror is free. R10 read the file under the term lock.
#[test]
fn a_legacy_resync_reads_the_tail_with_the_mirror_released() {
    let core = test_core();
    let id = Uuid::new_v4();
    cmd_terminal(&core, id, &["/k"]);
    let (tx, _rx) = sync_channel::<Arc<[u8]>>(1024);
    core.clients.lock().push(Arc::new(ClientConn {
        tx,
        attached: Mutex::new(std::iter::once(id).collect()),
        alive: AtomicBool::new(true), sock: None, token: None,
        scope: SCOPE_FULL,
        self_session: None,
        proto: 11,
    }));
    let (resync, go_resync) = testpoint::pause_for("exit-resync", id);
    let (tail, go_tail) = testpoint::pause_for("resync-tail-read", id);
    let c2 = core.clone();
    let launch = std::thread::spawn(move || c2.launch(id));
    resync.recv_timeout(T).expect("premise: the launch is about to resync its legacy client");
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("the spawn runs");
    ImmediateProcessor::new().advance(&mut *term.lock(), b"\x1b[?1049h");
    go_resync.send(()).expect("go");
    tail.recv_timeout(T).expect("premise: the live alt-screen resync reads the journal tail");
    let free = term.try_lock_unfair().is_some();
    go_tail.send(()).expect("go");
    assert_eq!(join_within(launch, 20, "the launch"), LaunchOutcome::Spawned);
    assert!(free, "the mirror is released while the journal tail is read");
    end_running(&core, id);
}

/// C-10 (Astra lock table): the shared flush tick never runs a pump that
/// may type into a terminal. The terminal-io tick is held (standing in for
/// a write parked on a stalled terminal's writer): the flush tick still
/// completes, and never reached it.
#[test]
fn the_flush_tick_never_waits_on_a_terminal_writer_pump() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 1);
    let (at, go) = testpoint::pause_for("io-tick", id);
    let c2 = core.clone();
    let tick = std::thread::spawn(move || c2.flush_tick());
    join_within(tick, 10, "the flush tick waited on the terminal-io pumps");
    assert!(!testpoint::trace_for(id).contains(&"io-tick"), "the flush tick never ran the terminal-io pumps");
    // Control: the io tick itself does reach them.
    let c3 = core.clone();
    let io = std::thread::spawn(move || c3.io_tick());
    at.recv_timeout(T).expect("the io tick runs the terminal-io pumps");
    go.send(()).expect("go");
    join_within(io, 10, "the io tick");
}

// ───────────────────────────── D: history ─────────────────────────────

/// D-1 (Neon 1 R10-1, Neon 2 N10-3): a remote claude closed by the LOCAL
/// prompt when the link died survived it — reattach #1 finds it still
/// running. Reattach #2 (a new daemon, from the sidecar) finds it ended
/// (exit 0, prompt 3): the running copy is closed as its own shell said,
/// and nothing is duplicated. R10 left the dead local close's identity
/// stamp beside the running copy's: two records with one identity matched
/// nothing — the running copy stuck open, a third claude appended.
#[test]
fn a_survived_foreign_close_never_forks_its_identity() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5))]);
    {
        let mut map = core.blocks.lock();
        let s = map.get_mut(&id).expect("store");
        s.open_block_from(blocks::shell_id("TOKOLD"), "claude".into(), 6, 1);
        s.on_pre_from(blocks::shell_id("LOCAL"), Some(255), 57, "C:\\".into(), 8, 1);
        s.on_prompt_start(8, 1);
    }
    markless_attach(&core, id);
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("claude"));
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let recs = recs_of(&core, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude", "claude"], "premise: the survived claude's running copy is kept");
    assert_eq!((recs[1].exit, recs[2].end_off, open_of(&core, id)), (Some(255), None, Some(2)), "premise: the running copy is the open record");
    let snap = core.blocks.lock().get(&id).map(blocks::BlockStore::snapshot).expect("store");
    snap.save(id);
    // Reattach #2, from the sidecar: claude ended (exit 0, prompt 3).
    let core2 = test_core();
    markless_held(&core2, id, &[]);
    markless_attach(&core2, id);
    replay(&core2, id, 150, exec("ls"));
    replay(&core2, id, 155, pre_n("/", 2));
    replay(&core2, id, 156, blocks::HookVerb::PromptStart);
    replay(&core2, id, 160, exec("claude"));
    replay(&core2, id, 165, pre_xn(0, 3));
    replay(&core2, id, 166, blocks::HookVerb::PromptStart);
    core2.persist_end_replay(id, persist::test_epoch(&core2, id), "complete");
    let recs = recs_of(&core2, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude", "claude"], "nothing duplicated on the second reattach");
    assert_eq!((recs[2].exit, recs[2].n, recs[2].end_off), (Some(0), 3, Some(166)), "the running copy closed as its own shell reported it");
    assert_eq!(open_of(&core2, id), None, "nothing is left running");
    persist::PersistFile::delete(id);
    blocks::BlockStore::delete_sidecar(id);
}

/// D-2 (Astra 11, second half): after adoption ONE command runs in front.
/// The retained claude's identity is unknown to the history (its prompt
/// was evicted from the ring), so nothing is matched or transferred — but
/// the history's newer command means the retained one ended there (the live
/// dangling-exec rule), its CLI block cleared. R10 kept both open and
/// pointed `open` at the last: the retained one stayed open for good (the
/// next exec closes only `open`).
#[test]
fn no_open_record_is_left_dangling_after_adoption() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("claude", 6, None)]);
    let epoch = core.blocks.lock().get(&id).map(|s| s.epoch).expect("store");
    core.cli_blocks.lock().insert(id, (epoch, 6));
    markless_attach(&core, id);
    replay(&core, id, 60, exec("claude"));
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let recs = recs_of(&core, id);
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude", "claude"], "kept: never merged on a guess");
    assert_eq!((recs[1].end_off, recs[1].exit, recs[1].n), (Some(60), None, 0), "the retained one ended where the newer command began — nothing transferred");
    assert_eq!(recs.iter().filter(|r| r.end_off.is_none()).count(), 1, "exactly one record is open");
    assert_eq!(open_of(&core, id), Some(2), "the newer command is the one in front");
    assert_eq!(core.cli_blocks.lock().get(&id), None, "the retained record's CLI block is cleared with its close");
    persist::PersistFile::delete(id);
}

/// D-3 (Astra 11, B1-6): two shell incarnations — the refused holder's
/// fallback rc and the later genuine creation — each start their prompt
/// counter at 1, so the same command at the same prompt has the same
/// counter in both. With their own tokens (B1-6 retires a creation token
/// once a fallback used it) they are distinct incarnations: the fallback's
/// interrupted claude (exit 130, its own prompt 2) and the genuine shell's
/// running claude (prompt 1) are two commands — the running one is kept
/// and in front. Control: ONE token for both (the R10 reuse) — the same
/// identity, and the running claude is taken for the fallback's closed one
/// and disappears (the hazard the distinct token removes).
#[test]
fn two_shell_incarnations_with_equal_counters_never_share_history() {
    for distinct in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        markless_held(&core, id, &[]);
        let fallback = if distinct { "FALLBACKTOK" } else { "TOKOLD" };
        {
            let mut map = core.blocks.lock();
            let s = map.get_mut(&id).expect("store");
            let sh = blocks::shell_id(fallback);
            s.on_pre_from(sh, Some(0), 1, "/".into(), 3, 1);
            s.open_block_from(sh, "claude".into(), 6, 1);
            s.on_pre_from(sh, Some(130), 2, "/".into(), 8, 1);
            s.on_prompt_start(8, 1);
        }
        markless_attach(&core, id);
        replay(&core, id, 50, pre_n("/", 1));
        replay(&core, id, 51, blocks::HookVerb::PromptStart);
        replay(&core, id, 60, exec("claude"));
        core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
        let recs = recs_of(&core, id);
        let running = recs.iter().filter(|r| r.cmd == "claude" && r.end_off.is_none()).count();
        if distinct {
            assert_eq!(recs.len(), 2, "both commands kept");
            assert_eq!((recs[0].exit, recs[0].n), (Some(130), 2), "the fallback's claude keeps its own close");
            assert_eq!((running, open_of(&core, id)), (1, Some(1)), "the genuine shell's claude runs, in front");
        } else {
            assert_eq!(running, 0, "premise (the hazard): one token for two shells loses the running command");
        }
        persist::PersistFile::delete(id);
    }
}

// ─────────────────────────── D: verification ───────────────────────────

/// D-4 (Astra D1 note): an R9-era checkpoint could list the OUTER token as
/// verified when only a nested shell had spoken. Read back from disk, an
/// unversioned record that credits the outer token while it records nested
/// shells withholds it: the outer shell is verified by a fresh hook of its
/// own, and the re-written (versioned) file no longer carries the old
/// credit. Controls: a versioned record, and an unversioned one without
/// nested shells (no other token could have been accepted), credit it.
#[test]
fn an_r9_era_outer_credit_needs_a_fresh_outer_hook() {
    for (versioned, nested) in [(false, true), (true, true), (false, false)] {
        let core = test_core();
        let id = Uuid::new_v4();
        idle_held(&core, id, true);
        persist::test_edit_file(&core, id, |f| {
            f.nested_tokens = if nested { vec!["NEST1".into()] } else { Vec::new() };
            f.verified_tokens = std::iter::once("TOKOLD".to_string()).chain(nested.then(|| "NEST1".to_string())).collect();
            f.verified_v = if versioned { persist::VERIFIED_V } else { 0 };
        });
        let f = persist::test_file(&core, id);
        f.save(id);
        // A new daemon reattaches from the file on disk.
        let core2 = test_core();
        idle_held(&core2, id, false);
        persist::test_edit_file(&core2, id, |f| *f = persist::PersistFile::load(id));
        assert_eq!(persist::test_file(&core2, id).verified_v, if versioned { persist::VERIFIED_V } else { 0 }, "premise: read from disk");
        idle_reattach(&core2, id);
        let outer = core2.blocks.lock().get(&id).map(|s| s.subtree_verified(0)).expect("store");
        let credited = versioned || !nested;
        assert_eq!(outer, credited, "versioned={versioned} nested={nested}: the outer token's recorded credit");
        if nested {
            assert!(core2.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(1)), "the nested shell's own credit stands");
        }
        assert!(core2.persist_sync_held(id), "premise: the checkpoint is re-written");
        let disk = persist::PersistFile::load(id);
        assert_eq!(disk.verified_v, persist::VERIFIED_V, "the re-written evidence is versioned");
        assert_eq!(disk.verified_tokens.contains(&"TOKOLD".to_string()), credited, "an ambiguous outer credit is never carried forward");
        if !credited {
            // The outer shell's own hook verifies it, durably.
            hook_of(&core2, id, 6, "TOKOLD", pre_n("/", 9));
            assert!(core2.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(0)), "a fresh outer hook verifies the outer shell");
            assert!(core2.persist_sync_held(id), "premise: the checkpoint is re-written");
            assert!(persist::PersistFile::load(id).verified_tokens.contains(&"TOKOLD".to_string()), "and the file records it");
        }
        persist::PersistFile::delete(id);
    }
}
