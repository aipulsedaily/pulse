//! Round 12, section CD: lifecycle, reconnect and history, through the
//! production paths. A child of `lockorder_tests`, whose fixtures it shares
//! (the core, sessions over real pseudoconsoles, the markless-reattach
//! fixtures). Every interleaving is forced with a testpoint barrier; every
//! wait is bounded and waits for an EVENT, never a sleep standing in for
//! one (the one loop that sleeps is the io dispatcher's own tick cadence).

use super::*;
use std::io::Write as _;
use std::sync::mpsc::{channel, Receiver, Sender};

const T: Duration = Duration::from_secs(20);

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

/// A GUI client of protocol `proto`, attached to `id`, with its queue.
fn attached_client(core: &Core, id: Uuid, proto: u32) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(4096);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::from([id])), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto });
    core.clients.lock().push(c.clone());
    (c, rx)
}

fn decode(f: &[u8]) -> Option<D2C> {
    crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(f)).ok()
}

/// Wait (bounded) for a frame of `id` that `pick` accepts.
fn wait_frame(rx: &Receiver<Arc<[u8]>>, what: &str, mut pick: impl FnMut(&D2C) -> bool) {
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let f = rx.recv_timeout(left).unwrap_or_else(|_| panic!("{what}"));
        if decode(&f).is_some_and(|m| pick(&m)) {
            return;
        }
    }
}

fn journal_len(core: &Core, id: Uuid) -> u64 {
    core.journal(id).map(|j| j.lock().absolute_len()).expect("journal")
}

type World = (u32, String, Vec<crate::state::BlockRec>, Option<usize>);

fn world_of(core: &Core, id: Uuid) -> World {
    let map = core.blocks.lock();
    let s = map.get(&id).expect("store");
    (s.epoch, s.token.clone(), s.recs.clone(), s.open)
}

// ─────────────────────── CD-1: a revoked reservation ───────────────────────

/// CD-1 (Neon 1 F1, Neon 2 N11-1, Astra 7 — consensus HIGH): a reconnect
/// attempt's launch is cancelled at `launch-spawned` while GUIs are
/// subscribed; the terminal holds an open command and its CLI key. The
/// revoked launch must roll back everything it suspended or staged and
/// give its spawn up exactly: the GUIs are subscribed again, no
/// expected-exit stamp is left (by id or otherwise), its exit is CLAIMED
/// (no `on_exit` runs for it — before or after a successor is spawned),
/// nothing was journaled (no seam, none of its output), and the open block,
/// the CLI key and the store's token and epoch are untouched. Then a user
/// Restore: its successor is never torn down by the revoked spawn's exit,
/// and the GUIs receive its output. Two legs: the revoked spawn's exit
/// report runs before the Restore, or after the successor exists.
///
/// R11 returned early from the publication's `None =>` arm: the GUIs stayed
/// unsubscribed for good, `mark_expected_exit(id)` stamped a living terminal
/// (the successor's next death consumed it — no ladder), the unclaimed exit
/// ran `on_exit` teardown on the living terminal (its open block closed, its
/// CLI key dropped, `Exited` broadcast), and the seam and rotation were
/// already committed.
#[test]
fn a_revoked_attempt_rolls_back_what_it_suspended_and_staged() {
    for report_first in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        cmd_terminal(&core, id, &["/k", "echo R12MARK"]);
        add_journal(&core, id);
        // The terminal's world: an open command and its CLI key.
        let mut st = blocks::BlockStore::empty();
        st.rotate("TOKA".into());
        st.open_block_from(blocks::shell_id("TOKA"), "claude".into(), 2, 1);
        core.blocks.lock().insert(id, st);
        let world = world_of(&core, id);
        core.cli_blocks.lock().insert(id, (world.0, 2));
        let jlen = journal_len(&core, id);
        let (legacy, lrx) = attached_client(&core, id, 11);
        let (modern, mrx) = attached_client(&core, id, crate::protocol::PROTO);
        let rung = reconnect::test_watch(&core, id);
        let (spawned, go) = testpoint::pause_for("launch-spawned", id);
        let cancelled = testpoint::arm_for("ingest-cancelled", id);
        let (reported, release) = testpoint::pause_for("exit-reported", id);
        let judged = testpoint::arm_any(&["exit-unclaimed", "exit-claimed"], id);
        let c2 = core.clone();
        let launch = std::thread::spawn(move || c2.launch_with(id, Some(rung), true));
        spawned.recv_timeout(T).expect("premise: the attempt's process exists, not yet published");
        assert!(!legacy.attached.lock().contains(&id), "premise: the launch suspended the attached GUIs");
        assert!(core.cancel_reconnect(id), "premise: the reservation is revoked");
        go.send(()).expect("go");
        assert_eq!(join_within(launch, 20, "the launch"), LaunchOutcome::NotLaunched, "leg {report_first}");
        cancelled.recv_timeout(T).expect("the revoked attempt's ingest was released and drained, ingesting nothing");
        // Everything rolled back, nothing committed.
        assert!(legacy.attached.lock().contains(&id) && modern.attached.lock().contains(&id), "leg {report_first}: the GUIs are subscribed again");
        assert!(!core.expected_exits.lock().contains(&id), "leg {report_first}: no expected-exit stamp on a living terminal");
        assert!(session::exit_drain(id).is_none(), "leg {report_first}: the given-up spawn's exit is claimed");
        assert_eq!(journal_len(&core, id), jlen, "leg {report_first}: nothing journaled — no seam, no output of the revoked spawn");
        assert_eq!(world_of(&core, id), world, "leg {report_first}: the store (token, epoch, the open block) is untouched");
        assert_eq!(core.cli_blocks.lock().get(&id), Some(&(world.0, 2)), "leg {report_first}: the CLI key is untouched");
        reported.recv_timeout(T).expect("premise: the revoked spawn's exit was reported (its kill)");
        if report_first {
            release.send(()).expect("release");
            assert_eq!(judged.recv_timeout(T), Ok("exit-unclaimed"), "no on_exit runs for a spawn never published");
            assert_eq!(world_of(&core, id), world, "the open block survived the revoked spawn's exit");
            assert_eq!(core.cli_blocks.lock().get(&id), Some(&(world.0, 2)), "the CLI key survived the revoked spawn's exit");
            let exited = std::iter::from_fn(|| lrx.try_recv().ok()).any(|f| matches!(decode(&f), Some(D2C::Exited { id: x, .. }) if x == id));
            assert!(!exited, "no Exited was broadcast for a spawn never published");
        }
        // A user Restore.
        assert_eq!(core.launch_with(id, None, true), LaunchOutcome::Spawned, "leg {report_first}: the restore spawned");
        let gen_b = core.sessions.lock().get(&id).map(|s| s.gen).expect("the successor runs");
        if !report_first {
            release.send(()).expect("release");
            assert_eq!(judged.recv_timeout(T), Ok("exit-unclaimed"), "the revoked spawn's late exit finalizes nothing");
        }
        assert!(!core.expected_exits.lock().contains(&id), "leg {report_first}: no stamp left for the successor's death");
        assert_eq!(core.sessions.lock().get(&id).map(|s| s.gen), Some(gen_b), "leg {report_first}: the successor is untouched");
        assert_eq!(core.state.lock().terminal(id).map(|t| t.status), Some(TermStatus::Running), "leg {report_first}: the successor stays Running");
        // The GUIs follow the restored terminal: the modern one is told to
        // re-attach, the legacy one receives its output.
        wait_frame(&mrx, "the modern GUI was reset onto the restored terminal", |m| matches!(m, D2C::Reset { id: x, .. } if *x == id));
        let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
        {
            let mut w = writer.lock();
            w.write_all(b"echo R12AFTER\r").expect("type");
            let _ = w.flush();
        }
        wait_frame(&lrx, "the legacy GUI receives the restored terminal's output", |m| {
            matches!(m, D2C::Output { id: x, bytes } if *x == id && bytes.windows(8).any(|w| w == b"R12AFTER"))
        });
        end_running(&core, id);
    }
}

// ─────────────────────── CD-2: one reservation per fire ───────────────────────

/// CD-2 (Astra medium): a reservation expires (its worker never reported)
/// and is re-queued; the rung fires again at the SAME `(sup, attempt)`.
/// The original, delayed worker is then released: it must not satisfy the
/// new fire's reservation (each fire has its own serial). R11 compared only
/// `(sup, attempt)`: the old worker launched FOR the new reservation and
/// bound its spawn to it.
#[test]
fn an_expired_reservations_worker_never_satisfies_its_refire() {
    let core = test_core();
    let id = Uuid::new_v4();
    cmd_terminal(&core, id, &["/k"]);
    let old = reconnect::test_watch(&core, id);
    let (claimed, go_old) = testpoint::pause_for("launch-claimed", id);
    let c2 = core.clone();
    let worker = std::thread::spawn(move || c2.launch_with(id, Some(old), true));
    claimed.recv_timeout(T).expect("premise: the old fire's launch is queued");
    // It never reports: the reservation expires and is re-queued.
    reconnect::test_backdate(&core, id, Duration::from_secs(121));
    core.pump_reconnects();
    assert_eq!(reconnect::test_rung(&core, id), Some((0, false)), "premise: re-queued at the same rung");
    core.reconnect_now("test");
    // The rung fires again — held right after its claim, the new
    // reservation standing.
    let (fired, go_pump) = testpoint::pause_for("reconnect-publish", id);
    let c3 = core.clone();
    let pump = std::thread::spawn(move || c3.pump_reconnects());
    fired.recv_timeout(T).expect("premise: the rung fired again");
    assert_eq!(reconnect::test_rung(&core, id), Some((1, true)), "premise: the refire's reservation stands at the same (sup, attempt)");
    // The old worker resumes.
    go_old.send(()).expect("go");
    assert_eq!(join_within(worker, 20, "the old worker"), LaunchOutcome::NotLaunched, "the expired fire's worker launched nothing");
    assert_eq!(reconnect::test_bound(&core, id), None, "nothing bound to the refire's reservation by another fire's worker");
    assert_eq!(core.state.lock().terminal(id).map(|t| t.status), Some(TermStatus::Dead), "still Dead");
    // The refire's own launch then runs and binds.
    let done = testpoint::arm_for("probe-launch-done", id);
    go_pump.send(()).expect("go");
    join_within(pump, 20, "the pump");
    done.recv_timeout(T).expect("the refire's launch finished");
    let gen = core.sessions.lock().get(&id).map(|s| s.gen).expect("the refire spawned");
    assert_eq!(reconnect::test_bound(&core, id), Some(gen), "the refire's own spawn holds its reservation");
    end_running(&core, id);
}

// ─────────────────────── CD-3: an empty replay ───────────────────────

/// CD-3 (Astra medium): an R10-era sidecar carries TWO open records (R10's
/// adoption left them). An idle markless reattach replays no hook at all —
/// and still leaves one command in front: the older open record ends where
/// the next began, the newer stays open, and the repaired records are
/// persisted. R11 returned before normalizing on an empty history (and
/// `restore_open` picks one): the older record stayed open for good.
#[test]
fn an_empty_replay_still_leaves_one_command_in_front() {
    let core = test_core();
    let id = Uuid::new_v4();
    // A real R10-era sidecar: two open records.
    let sh = blocks::shell_id("TOKOLD");
    let mut st = blocks::BlockStore::empty();
    st.open_block_from(sh, "claude".into(), 2, 1);
    st.open_block_from(sh, "vim".into(), 6, 1);
    let mut recs = st.recs.clone();
    recs[0].end_off = None;
    recs[0].ended_ms = None;
    recs[0].exit = None;
    let side = serde_json::json!({ "epoch": st.epoch, "base": 0, "recs": recs, "opened": [] });
    std::fs::create_dir_all(crate::state::journals_dir()).expect("dir");
    std::fs::write(crate::state::journals_dir().join(format!("{id}.blocks.json")), serde_json::to_vec(&side).expect("json")).expect("sidecar");
    markless_held(&core, id, &[]);
    assert_eq!(core.blocks.lock().get(&id).map(|s| s.recs.iter().filter(|r| r.end_off.is_none()).count()), Some(2), "premise: the R10 sidecar loaded with two open records");
    markless_attach(&core, id);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let (recs, open) = {
        let map = core.blocks.lock();
        let s = map.get(&id).expect("store");
        (s.recs.clone(), s.open)
    };
    assert_eq!((recs[0].end_off, recs[0].exit, recs[0].n), (Some(6), None, 0), "the older command ended where the next began — nothing invented");
    assert_eq!(recs[1].end_off, None, "the newer one runs");
    assert_eq!(open, Some(1), "it is the one in front");
    let disk = blocks::BlockStore::load(id);
    assert_eq!(disk.recs.iter().filter(|r| r.end_off.is_none()).count(), 1, "the repair is persisted");
    persist::PersistFile::delete(id);
    blocks::BlockStore::delete_sidecar(id);
}

// ─────────────────────── CD-4: block sidecar sequencing ───────────────────────

/// CD-4 (Astra): every save of a terminal's block sidecar is sequenced by
/// the snapshot it writes. A snapshot taken earlier but saved later (two
/// savers of one terminal racing: an ingest close, an exit, a launch's
/// rotation, a history adoption) never replaces a newer sidecar, and a save
/// still in flight for a deleted terminal never writes it back. While one
/// save is mid-write, another save of the same file waits for it (each has
/// its own temp file; R11 shared `{id}.blocks.json.tmp`).
#[test]
fn a_block_sidecar_only_moves_forward() {
    let _ = test_data_dir();
    let id = Uuid::new_v4();
    let mut live = blocks::BlockStore::empty();
    live.open_block_from(1, "one".into(), 2, 1);
    let older = live.snapshot();
    live.open_block_from(1, "two".into(), 9, 1);
    let newer = live.snapshot();
    assert!(newer.seq() > older.seq(), "premise: the snapshots are sequenced in the order they were taken");
    let cmds = |s: &blocks::BlockStore| s.recs.iter().map(|r| r.cmd.clone()).collect::<Vec<_>>();
    // The newer one is written while the older one's save is held mid-way.
    let (at, go) = testpoint::pause_for("sidecar-save", id);
    let saver = std::thread::spawn(move || older.save(id));
    at.recv_timeout(T).expect("premise: the older snapshot's save is under way");
    let (done_tx, done_rx) = channel();
    let n2 = newer.clone();
    let second = std::thread::spawn(move || {
        n2.save(id);
        let _ = done_tx.send(());
    });
    go.send(()).expect("go");
    join_within(saver, 20, "the older save");
    done_rx.recv_timeout(T).expect("the newer save finished");
    join_within(second, 20, "the newer save");
    assert_eq!(cmds(&blocks::BlockStore::load(id)), vec!["one", "two"], "the newest snapshot is the sidecar");
    // Saved in the other order: the late older snapshot is dropped.
    let mut live2 = blocks::BlockStore::empty();
    live2.open_block_from(1, "a".into(), 2, 1);
    let early = live2.snapshot();
    live2.open_block_from(1, "b".into(), 9, 1);
    let late = live2.snapshot();
    late.save(id);
    early.save(id);
    assert_eq!(cmds(&blocks::BlockStore::load(id)), vec!["a", "b"], "a snapshot older than the written one never replaces it");
    // A deletion fences off every snapshot taken before it.
    let stale = live2.snapshot();
    blocks::BlockStore::delete_sidecar(id);
    stale.save(id);
    assert!(!crate::state::journals_dir().join(format!("{id}.blocks.json")).exists(), "a deleted terminal's sidecar is never written back");
    let temps = std::fs::read_dir(crate::state::journals_dir())
        .expect("dir")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&id.to_string()) && e.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(temps, 0, "no temp file is left behind");
}

// ─────────────────────── CD-5: per-terminal io lanes ───────────────────────

/// A PTY writer that is genuinely stuck: its `write` blocks (the input
/// buffer of a console that stopped reading) until released.
struct StalledPty {
    entered: Sender<()>,
    release: Receiver<()>,
}

impl std::io::Write for StalledPty {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let _ = self.entered.send(());
        let _ = self.release.recv();
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A PTY writer that reports every write.
struct Recorder(Sender<Vec<u8>>);

impl std::io::Write for Recorder {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let _ = self.0.send(b.to_vec());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn set_writer(core: &Core, id: Uuid, w: Box<dyn std::io::Write + Send>) {
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(Mutex::new(w));
    }
}

/// A running terminal whose chain re-establish has step `cmd` due (its
/// hooked prompt settled).
fn step_due(core: &Core, id: Uuid, cmd: &str) {
    core.arm_reestablish(id, vec![cmd.into()], None);
    assert!(core.reestablish_on_pre(id), "premise: the hooked prompt makes the step due");
}

/// Wait (bounded) until the recorder saw `needle`.
fn wait_typed(rx: &Receiver<Vec<u8>>, needle: &[u8], what: &str) {
    let deadline = Instant::now() + T;
    let mut got = Vec::new();
    while !got.windows(needle.len()).any(|w| w == needle) {
        let left = deadline.saturating_duration_since(Instant::now());
        got.extend(rx.recv_timeout(left).unwrap_or_else(|_| panic!("{what}: typed so far {:?}", String::from_utf8_lossy(&got))));
    }
}

fn io_terminal(core: &Core, id: Uuid, gen: u64) {
    add_ssh_terminal(core, id);
    add_session(core, id, gen);
    add_journal(core, id);
}

/// CD-5 (Opus A low, Astra lock table): terminal A's step is typed into a
/// writer that is genuinely stuck (blocked inside `write`, holding A's
/// `Session.writer`), and then terminal B has a step due. The production
/// dispatcher (`io_dispatch`, `pump-io`'s tick) types B's step while A's
/// lane stays blocked. R11 ran the four io pumps one after another over
/// every terminal on one thread: A's write stopped B's step (and every other
/// terminal's injections, completion, held input and timers).
#[test]
fn a_blocked_terminal_writer_never_delays_another_terminals_io() {
    let core = test_core();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    io_terminal(&core, a, 1);
    io_terminal(&core, b, 2);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    set_writer(&core, a, Box::new(StalledPty { entered: entered_tx, release: release_rx }));
    let (b_tx, b_rx) = channel();
    set_writer(&core, b, Box::new(Recorder(b_tx)));
    step_due(&core, a, "echo A");
    let stop = Arc::new(AtomicBool::new(false));
    let (c2, stop2) = (core.clone(), stop.clone());
    // The production dispatcher, at pump-io's cadence (faster).
    let dispatcher = std::thread::spawn(move || {
        let mut lanes = IoLanes::default();
        while !stop2.load(Ordering::SeqCst) {
            c2.io_dispatch(&mut lanes);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    entered_rx.recv_timeout(T).expect("premise: A's step is being typed and A's writer is stuck inside the write");
    let busy = testpoint::arm_for("io-lane-busy", a);
    step_due(&core, b, "echo B");
    busy.recv_timeout(T).expect("premise: A's lane is still inside its write while B's step is due");
    wait_typed(&b_rx, b"echo B", "B's step is typed while A's writer stays blocked");
    let _ = release_tx.send(());
    stop.store(true, Ordering::SeqCst);
    join_within(dispatcher, 20, "the dispatcher");
}

/// CD-5 (Opus A low N2): when the `pump-io` thread cannot start, the flush
/// tick dispatches the terminal-io work. R11 only logged it: held windows,
/// injections, completion and the chain re-establish never advanced.
#[test]
fn the_flush_tick_dispatches_io_when_pump_io_cannot_start() {
    let core = test_core();
    let b = Uuid::new_v4();
    io_terminal(&core, b, 3);
    let (b_tx, b_rx) = channel();
    set_writer(&core, b, Box::new(Recorder(b_tx)));
    let on_flush = AtomicBool::new(false);
    TEST_IO_PUMP_REFUSED.with(|r| r.set(true));
    core.start_io_pump(&on_flush);
    TEST_IO_PUMP_REFUSED.with(|r| r.set(false));
    assert!(on_flush.load(Ordering::SeqCst), "the failure hands the dispatch to the flush tick");
    step_due(&core, b, "echo B");
    // The flush thread's duty, tick after tick, until the step is typed.
    let deadline = Instant::now() + T;
    let mut lanes = IoLanes::default();
    let mut got = Vec::new();
    while !got.windows(6).any(|w| w == b"echo B") {
        assert!(Instant::now() < deadline, "the step was typed from the flush tick");
        core.flush_io_duty(&on_flush, &mut lanes);
        if let Ok(bytes) = b_rx.recv_timeout(Duration::from_millis(100)) {
            got.extend(bytes);
        }
    }
}

// ─────────────────────── CD-6: logging under locks ───────────────────────

/// CD-6 (Astra lock table): a link proof of a spawn the ladder is not about
/// is LOGGED with `sessions` and `reconnects` released (the logger writes a
/// file). R11 logged it inside the `sessions → reconnects` hold.
#[test]
fn a_mismatched_link_proof_is_logged_with_the_locks_released() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 5);
    reconnect::test_manual_bound(&core, id, 9);
    let (at, go) = testpoint::pause_for("reconnect-proof-elsewhere", id);
    let c2 = core.clone();
    let proof = std::thread::spawn(move || c2.resolve_reconnect_for(id, 5));
    at.recv_timeout(T).expect("premise: the proof was judged another spawn's");
    let free = core.sessions.try_lock().is_some() && core.reconnects.try_lock().is_some();
    go.send(()).expect("go");
    join_within(proof, 20, "the proof");
    assert!(free, "logged with sessions and reconnects released");
    assert_eq!(reconnect::test_bound(&core, id), Some(9), "the other spawn's supervision is left alone");
}
