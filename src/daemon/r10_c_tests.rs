//! Round 10, section C: lifecycle — launch admission vs retirement, the
//! reconnect ladder's identity and publication, the pipe lane's early exit.
//! Production paths only; every premise is a testpoint barrier or the
//! observable state, never a sleep. Generation-labelled events
//! (`testpoint::hit_gen` / `gtrace_for`) order the lifecycle assertions.

use super::*;
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

fn test_core() -> Arc<Core> {
    let dir = super::lockorder_tests::test_data_dir();
    Arc::new(Core {
        state: Mutex::new(SharedState::default()),
        state_file: dir.join(format!("state-{}.json", Uuid::new_v4())),
        sessions: Mutex::new(HashMap::new()),
        journals: Mutex::new(HashMap::new()),
        clients: Mutex::new(Vec::new()),
        blocks: Mutex::new(HashMap::new()),
        fast_exits: Mutex::new(HashMap::new()),
        size_want: Mutex::new(HashMap::new()),
        launching: Mutex::new(HashSet::new()),
        cli_blocks: Mutex::new(HashMap::new()),
        nested_open: Mutex::new(HashSet::new()),
        last_error_ms: AtomicU64::new(0),
        waiters: Mutex::new(Vec::new()),
        waiter_count: AtomicUsize::new(0),
        subs: Mutex::new(Vec::new()),
        sub_count: AtomicUsize::new(0),
        ctl_tokens: Mutex::new(ctl_tokens::TokenFile::default()),
        spawn_times: Mutex::new(HashMap::new()),
        expected_exits: Mutex::new(HashSet::new()),
        reconnects: Mutex::new(HashMap::new()),
        reestablish: Mutex::new(HashMap::new()),
        nested_retry: Mutex::new(HashMap::new()),
        nested_life: Mutex::new(HashMap::new()),
        nesthooks: Mutex::new(HashMap::new()),
        persist: Mutex::new(HashMap::new()),
        completion: Mutex::new(HashMap::new()),
        comp_quiet: Mutex::new(HashMap::new()),
        probe_rt: Arc::new(remote_probe::Runtime::new()),
        probing: Mutex::new(HashSet::new()),
        hook_homes: Mutex::new(HashMap::new()),
        wsl_reg_next: Mutex::new(HashMap::new()),
        claude_reports: Mutex::new(HashMap::new()),
        snapshot_order: Mutex::new(()),
        hints: HintPool::with_shape(2, 0),
        state_save: StateSaveDebounce::default(),
    })
}

#[derive(Debug)]
struct NoKill;
impl portable_pty::ChildKiller for NoKill {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(NoKill)
    }
}

/// A published session of generation `gen` over a real (childless)
/// pseudoconsole, its exit registered.
fn add_session(core: &Core, id: Uuid, gen: u64) {
    let size = portable_pty::PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
    let pair = portable_pty::native_pty_system().openpty(size).expect("pty");
    let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(pair.master.take_writer().expect("writer")));
    let (tx, _rx) = std::sync::mpsc::channel();
    let term = Arc::new(FairMutex::new(Term::new(
        alacritty_terminal::term::Config::default(),
        &alacritty_terminal::term::test::TermSize::new(80, 24),
        EventProxy::new(tx),
    )));
    let s = Session {
        writer,
        master: Arc::new(Mutex::new(pair.master)),
        killer: Box::new(NoKill),
        gen,
        term,
        preface: Arc::new(Mutex::new(serialize::Preface::default())),
        root_pid: None,
        osc_cwd: Arc::new(Mutex::new(None)),
        win32_input: Arc::new(AtomicBool::new(false)),
        prompt: Arc::new(Mutex::new(None)),
        last_output: Arc::new(AtomicU64::new(0)),
        in_flight: Arc::new(AtomicU64::new(0)),
        mute_fanout: Arc::new(AtomicBool::new(false)),
        publish_gate: None,
        exit_gate: {
            let g = session::new_gate();
            session::resolve_gate(&g, session::Publication::Published);
            g
        },
    };
    session::register_exit(id, gen, session::new_drain());
    core.sessions.lock().insert(id, s);
}

fn add_ssh_terminal(core: &Core, id: Uuid) {
    core.state.lock().terminals.push(TerminalMeta {
        id,
        name: "r10c".into(),
        folder: None,
        kind: TermKind::Shell,
        program: "ssh".into(),
        args: vec!["u@h".into()],
        cwd: Default::default(),
        order: 0,
        auto_restore: true,
        launched_once: true,
        status: TermStatus::Running,
        last_cols: 80,
        last_rows: 24,
        live_cwd: None,
        inner_cli: None,
        hooked: true,
        shell_cfg: None,
        color_tag: None,
        asleep: false,
        reconnecting: false,
        nested_chain: None,
        retry_attempt: 0,
        retry_next_s: 0,
        persist: None,
    });
}

/// A Dead terminal whose every spawn is a cmd that exits at once.
fn quick_exit_terminal(core: &Core, id: Uuid) {
    add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/c".into(), "exit 7".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
    }
}

fn status_of(core: &Core, id: Uuid) -> Option<TermStatus> {
    core.state.lock().terminal(id).map(|t| t.status)
}

/// Join `job`, failing (with `what`) if it does not finish within `secs` —
/// a bounded wait for an EVENT (its completion), never a sleep.
fn join_within<T: Send + 'static>(job: JoinHandle<T>, secs: u64, what: &str) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(job.join());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(r) => r.expect("the job panicked"),
        Err(_) => panic!("{what}"),
    }
}

const T: Duration = Duration::from_secs(20);

/// The generation event `name` was recorded under in `id`'s trace, the
/// first time (index, gen).
fn first_event(id: Uuid, name: &str) -> (usize, u64) {
    let g = testpoint::gtrace_for(id);
    g.iter()
        .position(|(n, _)| *n == name)
        .map(|i| (i, g[i].1))
        .unwrap_or_else(|| panic!("{name} never recorded: {g:?}"))
}

/// Index of (`name`, `gen`) in `id`'s generation trace.
fn event_at(id: Uuid, name: &str, gen: u64) -> usize {
    let g = testpoint::gtrace_for(id);
    g.iter()
        .position(|(n, x)| *n == name && *x == gen)
        .unwrap_or_else(|| panic!("({name}, gen {gen}) never recorded: {g:?}"))
}

/// Launch spawn A (it exits at once) with its exit held at `hold`; the
/// sender that releases it.
fn spawn_a_held_at(core: &Arc<Core>, id: Uuid, hold: &'static str) -> Sender<()> {
    let (at, go) = testpoint::pause_for(hold, id);
    let a = core.clone();
    assert_eq!(join_within(std::thread::spawn(move || a.launch(id)), 20, "launch A"), LaunchOutcome::Spawned);
    at.recv_timeout(T).unwrap_or_else(|_| panic!("premise: A's exit reached {hold}"));
    go
}

/// R10-C1, ordering 1 — the retirement registered FIRST: a restore from a
/// GUI connection is never parked on it (R9-2: up to 15 s of every frame
/// of that GUI). The connection thread returns at once; a worker waits; the
/// successor is admitted only after A's retirement ended, labelled with
/// A's generation.
#[test]
fn a_restore_from_a_connection_never_waits_out_a_retirement() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    let go_a = spawn_a_held_at(&core, id, "exit-dead-published");
    let (_, gen_a) = first_event(id, "retire-begin");
    assert_eq!(status_of(&core, id), Some(TermStatus::Dead), "premise: launchable again");
    let waits = testpoint::arm_for("launch-awaits-retirement", id);
    let done = testpoint::arm_for("probe-launch-done", id);
    let c2 = core.clone();
    let conn = std::thread::spawn(move || c2.launch_from_conn(id));
    join_within(conn, 10, "the connection thread was parked on the previous exit's retirement");
    assert!(
        !testpoint::gtrace_for(id).contains(&("retire-end", gen_a)),
        "premise: A's retirement is still running when the connection thread is free"
    );
    waits.recv_timeout(T).expect("a worker waits out the retirement instead");
    go_a.send(()).expect("release A");
    done.recv_timeout(T).expect("the worker's launch finished");
    let ended = event_at(id, "retire-end", gen_a);
    let admitted = event_at(id, "launch-admitted", gen_a);
    assert!(ended < admitted, "B admitted only after A's retirement ended: {:?}", testpoint::gtrace_for(id));
}

/// R10-C1, ordering 2 — the launch FIRST: it has claimed its id while A is
/// still running (before A's retirement exists), then A's retirement
/// registers and publishes Dead. The launch reads that Dead and must then
/// wait for A's retirement to end (R9 checked the retirement before
/// reading Dead: it started B inside A's cleanup — Neon R9-2, Astra 5).
#[test]
fn a_launch_already_past_its_claim_waits_for_the_exit_that_follows() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    // A spawned; its exit claimed but not yet retiring (session still in
    // the map, the terminal still Running).
    let go_claimed = spawn_a_held_at(&core, id, "exit-claimed");
    assert_eq!(status_of(&core, id), Some(TermStatus::Running), "premise: A still running");
    assert!(
        !testpoint::gtrace_for(id).iter().any(|(n, _)| *n == "retire-begin"),
        "premise: no retirement registered yet"
    );
    // B's launch claims the id and stops right there.
    let (b_claimed, go_b) = testpoint::pause_for("launch-claimed", id);
    let b = core.clone();
    let launcher = std::thread::spawn(move || b.launch(id));
    b_claimed.recv_timeout(T).expect("premise: B claimed the id while A was running");
    // A retires up to its Dead publication.
    let (dead, go_dead) = testpoint::pause_for("exit-dead-published", id);
    go_claimed.send(()).expect("release A's exit");
    dead.recv_timeout(T).expect("premise: A published the terminal Dead");
    let (_, gen_a) = first_event(id, "retire-begin");
    // B resumes: it reads Dead; whatever it does next, first.
    let next = testpoint::arm_any(&["launch-awaits-retirement", "launch-admitted"], id);
    go_b.send(()).expect("release B");
    let first = next.recv_timeout(T).expect("B reached admission");
    assert_eq!(first, "launch-awaits-retirement", "B must not be admitted while A is still retiring");
    go_dead.send(()).expect("release A");
    assert_eq!(join_within(launcher, 20, "launch B"), LaunchOutcome::Spawned);
    let ended = event_at(id, "retire-end", gen_a);
    let admitted = event_at(id, "launch-admitted", gen_a);
    assert!(ended < admitted, "B admitted only after A's retirement ended: {:?}", testpoint::gtrace_for(id));
}

/// R10-C1 (Opus A R9-2): a restore whose admission times out is SAID —
/// never a silent `Coalesced` that loses the click.
#[test]
fn a_restore_that_cannot_be_admitted_is_said() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    let go_a = spawn_a_held_at(&core, id, "exit-dead-published");
    let (tx, rx) = sync_channel::<Arc<[u8]>>(256);
    core.clients.lock().push(Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: crate::protocol::PROTO,
    }));
    TEST_ADMIT_MAX.lock().get_or_insert_with(HashMap::new).insert(id, Duration::from_millis(200));
    let done = testpoint::arm_for("probe-launch-done", id);
    core.launch_from_conn(id);
    done.recv_timeout(T).expect("the admission gave up");
    assert!(
        !testpoint::trace_for(id).contains(&"on-exit-done"),
        "premise: A's retirement was still running at the bound"
    );
    let said = rx.try_iter().any(|f| {
        matches!(read_frame::<_, D2C>(&mut &f[..]), Ok(D2C::Error { message }) if message.contains("r10c") && message.contains("not restarted"))
    });
    assert!(said, "the refused restore is said to the GUI");
    assert_eq!(status_of(&core, id), Some(TermStatus::Dead), "nothing was launched");
    let exited = testpoint::arm_for("on-exit-done", id);
    go_a.send(()).expect("release A");
    exited.recv_timeout(T).expect("A retired");
    TEST_ADMIT_MAX.lock().get_or_insert_with(HashMap::new).remove(&id);
}

/// R10-C2 (Astra 6): an OLD exit never advances or stops a NEW ladder.
/// A's exit is held after it published Dead; a new supervision then fires
/// its first rung (watching, its launch waiting out A's retirement). A —
/// whose screen carries an auth rejection — then judges its exit: the new
/// rung is not A's spawn, so it stands (R9: A consumed whatever entry was
/// watching and stopped the new ladder on A's own tail).
#[test]
fn an_old_exit_never_drives_a_new_ladder() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.args = vec!["/d".into(), "/c".into(), "echo Permission denied (publickey).& exit 255".into()];
    }
    let go_a = spawn_a_held_at(&core, id, "exit-dead-published");
    let (_, gen_a) = first_event(id, "retire-begin");
    assert!(core.reconnects.lock().get(&id).is_none(), "premise: no ladder yet");
    // A new supervision, due now; the pump fires its first rung.
    reconnect::test_wait_due(&core, id);
    let waits = testpoint::arm_for("launch-awaits-retirement", id);
    let done = testpoint::arm_for("probe-launch-done", id);
    core.pump_reconnects();
    waits.recv_timeout(T).expect("premise: the new rung's launch waits out A's retirement");
    assert_eq!(reconnect::test_rung(&core, id), Some((1, true)), "premise: the new rung is in flight");
    // A judges its exit (held right after).
    let (judged, go_judged) = testpoint::pause_for("ladder-exit-judged", id);
    go_a.send(()).expect("release A");
    judged.recv_timeout(T).expect("A's exit judged its ladder");
    event_at(id, "ladder-exit-judged", gen_a);
    assert_eq!(
        reconnect::test_rung(&core, id),
        Some((1, true)),
        "A's exit left the new supervision's rung as it was (neither advanced nor stopped)"
    );
    assert_eq!(reconnect::test_bound(&core, id), None, "not bound to any spawn yet");
    go_judged.send(()).expect("go");
    done.recv_timeout(T).expect("the new rung's launch finished");
}

/// R10-C2 (Astra 6 second race; Opus A R9-4): a ladder's Snapshot-visible
/// state is published after its map hold, so a later transition can be
/// shown first. Held between its map transition and its publication, a
/// stale publication is dropped: (1) an exit's new supervision vs a Cancel
/// — no flag left on with no ladder; (2) a failed attempt's progress vs a
/// Cancel — no progress on a cancelled ladder.
#[test]
fn a_stale_ladder_publication_never_overwrites_a_later_one() {
    // (1) insert, then Cancel before the insert is shown.
    {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let drain = session::exit_drain(id).expect("session");
        session::drain_settle(&drain, true);
        persist::test_install_held(&core, id, 3);
        let (publishing, go) = testpoint::pause_for("reconnect-publish", id);
        let c2 = core.clone();
        let exit = std::thread::spawn(move || c2.on_exit(id, 3, Some(255)));
        publishing.recv_timeout(T).expect("premise: the exit inserted a supervision, not yet shown");
        assert!(core.reconnects.lock().contains_key(&id), "premise: the supervision exists");
        assert!(core.cancel_reconnect(id), "premise: cancelled in between");
        go.send(()).expect("go");
        join_within(exit, 20, "on_exit");
        assert!(!core.reconnects.lock().contains_key(&id), "the cancel stands");
        let t = core.state.lock().terminal(id).cloned().expect("meta");
        assert!(!t.reconnecting, "no reconnecting flag left on with no ladder");
    }
    // (2) a failed attempt's advance, then Cancel before it is shown.
    {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        if let Some(t) = core.state.lock().terminal_mut(id) {
            t.status = TermStatus::Dead;
        }
        let rung = reconnect::test_watch(&core, id);
        let (publishing, go) = testpoint::pause_for("reconnect-publish", id);
        let c2 = core.clone();
        let adv = std::thread::spawn(move || c2.advance_reconnect_current(id, rung));
        publishing.recv_timeout(T).expect("premise: advanced, not yet shown");
        assert!(core.cancel_reconnect(id), "premise: cancelled in between");
        go.send(()).expect("go");
        assert!(join_within(adv, 20, "advance"), "premise: it advanced");
        let t = core.state.lock().terminal(id).cloned().expect("meta");
        assert_eq!(
            (t.reconnecting, t.retry_attempt, t.retry_next_s),
            (false, 0, 0),
            "no progress shown on a cancelled ladder"
        );
    }
}

/// R10-C2: the pump ADOPTS a terminal restored while its ladder waited —
/// bound to that running spawn: its own exit advances the rung; an exit of
/// any other generation leaves it alone.
#[test]
fn an_adopted_restore_is_judged_by_its_own_exit_only() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 5);
    reconnect::test_wait_due(&core, id);
    core.pump_reconnects();
    assert_eq!(reconnect::test_rung(&core, id), Some((0, true)), "premise: the running spawn was adopted");
    assert_eq!(reconnect::test_bound(&core, id), Some(5), "bound to the spawn it adopted");
    // An older generation's exit, finalized late, claims nothing here.
    core.maybe_schedule_reconnect(id, 4, Some(255), false, false, &[]);
    assert_eq!(reconnect::test_rung(&core, id), Some((0, true)), "another spawn's exit leaves the rung alone");
    // Its own exit (drained) advances it.
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    core.on_exit(id, 5, Some(255));
    assert!(reconnect::test_waiting(&core, id), "the adopted spawn's own exit advanced the rung");
}

/// powershell arguments: write `ready`, wait for one byte of stdin (the
/// HELLO), write `rest`, exit.
fn pipe_emitter(ready: &[u8], rest: &[u8]) -> Vec<String> {
    let list = |b: &[u8]| b.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",");
    vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        format!(
            "$o=[Console]::OpenStandardOutput(); $i=[Console]::OpenStandardInput(); \
             $r=[byte[]]@({}); $o.Write($r,0,$r.Length); $o.Flush(); \
             $b=New-Object byte[] 1; [void]$i.Read($b,0,1); \
             $p=[byte[]]@({}); $o.Write($p,0,$p.Length); $o.Flush()",
            list(ready),
            list(rest)
        ),
    ]
}

/// R10-C3 (Astra 7): a held PIPE-lane spawn whose child writes its
/// session's end (`hexit`) and exits BEFORE the launch published it — the
/// pipe lane has no console waiting on a startup reply, so it can. Its
/// output is ingested before its exit is classified: the attempt ended on
/// purpose and its ladder is stopped, never retried (R9 cancelled that
/// ingest: the `hexit` was discarded behind a "drained" verdict).
#[test]
fn a_pipe_spawn_that_ends_before_publication_is_ingested_before_its_exit_is_judged() {
    use pulse_hold::wire::pipe;
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    TEST_FAKE_HELD.lock().insert(id);
    // The far side: READY, then (after the HELLO) the session's end as the
    // holder says it — `hexit` under the token the HELLO carried.
    let far: session::TestPipe = Box::new(|htok: &str| {
        let mut out = pulse_hold::verbs::osc(htok, pulse_hold::verbs::HEXIT, r#"{"code":3}"#);
        out.extend_from_slice(b"logout\r\n");
        ("powershell.exe".into(), pipe_emitter(&pipe::frame(pipe::READY, b"{}"), &pipe::frame(pipe::OUTPUT, &out)))
    });
    session::TEST_PIPE.lock().get_or_insert_with(HashMap::new).insert(id, far);
    let rung = reconnect::test_watch(&core, id);
    let (spawned, go) = testpoint::pause_for("launch-spawned", id);
    let deferred = testpoint::arm_for("exit-deferred", id);
    let exited = testpoint::arm_for("on-exit-done", id);
    let done = testpoint::arm_for("probe-launch-done", id);
    core.probe_aware_launch(id, Some(rung));
    spawned.recv_timeout(T).expect("premise: the pipe spawn exists, not yet published");
    assert!(
        session::TEST_PIPE.lock().as_ref().is_some_and(|m| !m.contains_key(&id)),
        "premise: the spawn took the pipe lane"
    );
    deferred.recv_timeout(T).expect("premise: its child exited before publication");
    go.send(()).expect("go");
    exited.recv_timeout(T).expect("the exit was finalized");
    done.recv_timeout(T).expect("the launch finished");
    let (_, gen) = first_event(id, "ladder-exit-judged");
    assert_eq!(first_event(id, "retire-begin").1, gen, "premise: the attempt's own exit judged its ladder");
    assert!(
        !core.reconnects.lock().contains_key(&id),
        "a session that ended on purpose (its hexit, written before publication) is never retried"
    );
    TEST_FAKE_HELD.lock().remove(&id);
}
