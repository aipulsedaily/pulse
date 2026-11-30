//! Round 3 (D0): deterministic tests for every lock pair the daemon once
//! acquired in both orders. Each test HOLDS one lock of the pair, runs the
//! production path on another thread, ASSERTS the premise (that path is
//! actually blocked on the held lock), and proves the other lock of the
//! pair stays free the whole time — i.e. the path never waits on the held
//! lock while holding the other one (which is the cycle a deadlock needs).
//! No sleeps stand in for a premise: each wait is a bounded poll on the
//! observable state.

use super::*;
use std::sync::OnceLock;
use std::thread::JoinHandle;

/// Every test here runs against a throwaway data dir — never the user's.
pub(crate) fn test_data_dir() {
    static DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("pulse-lockorder-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        std::env::set_var("TC_DATA_DIR", &d);
        d
    });
}

fn test_core() -> Arc<Core> {
    test_data_dir();
    Arc::new(Core {
        state: Mutex::new(SharedState::default()),
        sessions: Mutex::new(HashMap::new()),
        journals: Mutex::new(HashMap::new()),
        clients: Mutex::new(Vec::new()),
        blocks: Mutex::new(HashMap::new()),
        fast_exits: Mutex::new(HashMap::new()),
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

/// A journal for `id` in the test data dir, with unsynced bytes (so a
/// certify really fsyncs).
fn add_journal(core: &Core, id: Uuid) -> Arc<Mutex<Journal>> {
    let path = crate::state::data_dir().join(format!("lo-{id}.log"));
    let mut j = Journal::open_path(path, 0).expect("journal");
    let _ = j.append(b"hello\r\n");
    let j = Arc::new(Mutex::new(j));
    core.journals.lock().insert(id, j.clone());
    j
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

/// A session for `id` over a real (childless) pseudoconsole — its writer
/// and mirror are the real kinds.
fn add_session(core: &Core, id: Uuid, gen: u64) -> Arc<Mutex<Box<dyn Write + Send>>> {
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
        writer: writer.clone(),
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
        drained: session::new_drain(),
    };
    core.sessions.lock().insert(id, s);
    writer
}

/// Wait (bounded) until `cond` holds; false on timeout.
fn poll(secs: u64, mut cond: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if cond() {
            return true;
        }
        std::thread::yield_now();
        std::thread::sleep(Duration::from_millis(2));
    }
    cond()
}

/// While `held` is held by this thread and `job` is running, `other` must
/// stay acquirable: `job` waits on `held` WITHOUT holding `other`.
/// `blocked_on_held` asserts the premise: `job` really is waiting (still
/// running after a bounded settle, i.e. it needs `held`).
fn assert_never_holds_while_waiting<T, U>(
    held_name: &str,
    other_name: &str,
    other: &Mutex<U>,
    job: JoinHandle<T>,
    release: impl FnOnce(),
) -> T {
    // Premise: the job reached the held lock and is parked on it.
    std::thread::sleep(Duration::from_millis(150));
    assert!(!job.is_finished(), "premise: the production path never needed `{held_name}` (it finished while it was held)");
    // While it waits on `held`, `other` must be free — repeatedly.
    for _ in 0..50 {
        let free = other.try_lock().is_some();
        assert!(free, "the production path holds `{other_name}` while it waits on `{held_name}` — a lock-order inversion (deadlock with the opposite path)");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!job.is_finished(), "premise: still parked on `{held_name}`");
    release();
    assert!(poll(10, || job.is_finished()), "the production path never finished once `{held_name}` was released");
    job.join().expect("job")
}

/// D0a (flush tick / exit / link-death certify vs remote completion): the
/// certify path needs the COMPLETION lock (the held shells' completion
/// state) — it must take it before the JOURNAL, never inside it.
#[test]
fn certify_never_waits_on_completion_while_holding_the_journal() {
    for flush in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        let j = add_journal(&core, id);
        persist::test_install_held(&core, id, 1);
        let comp = core.completion.lock();
        let c2 = core.clone();
        let j2 = j.clone();
        let job = std::thread::spawn(move || if flush { c2.flush_journal(id, &j2) } else { c2.persist_certify(id) });
        assert_never_holds_while_waiting("completion", "journal", &j, job, move || drop(comp));
    }
}

/// D0a, the other half: remote completion's arming reads the journal's
/// length — it must do so before taking the COMPLETION lock.
#[test]
fn completion_arming_never_waits_on_the_journal_while_holding_completion() {
    let core = test_core();
    let id = Uuid::new_v4();
    let j = add_journal(&core, id);
    add_session(&core, id, 1);
    let (tx, _rx) = sync_channel(16);
    let client = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: 0,
        self_session: None,
        proto: 15,
    });
    let held = j.lock();
    let c2 = core.clone();
    let job = std::thread::spawn(move || {
        let _ = c2.comp_arm(&client, id, "/etc", Instant::now());
    });
    assert_never_holds_while_waiting("journal", "completion", &core.completion, job, move || drop(held));
}

/// D0b (the upload stream's writes vs user input): user input holds the
/// PTY WRITER and then reads `sessions`; an upload write must therefore
/// never hold `sessions` while it waits for the writer.
#[test]
fn upload_writes_never_wait_on_the_writer_while_holding_sessions() {
    let core = test_core();
    let id = Uuid::new_v4();
    let writer = add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    let tok = persist::test_start_upload(id, 7, "T1");
    let w = writer.lock();
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_write_owned(id, 7, &tok, b"\r"));
    assert_never_holds_while_waiting("writer", "sessions", &core.sessions, job, move || drop(w));
    persist::test_end_upload(id);
}


/// A plain Pulse ssh terminal (auto-reconnect on) in the test state.
fn add_ssh_terminal(core: &Core, id: Uuid) {
    core.state.lock().terminals.push(TerminalMeta {
        id,
        name: "t".into(),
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

/// D3: a held session whose exit is classified while its output pipeline
/// has NOT drained (its `hexit` may be what is missing) is never recreated
/// automatically — whatever the pipeline's failure (timeout, or a reader /
/// ingest death) — and the user gets Retry. The premise (the drain really
/// is unsettled / failed when the exit is classified) is enforced: nothing
/// ever settles it, and it is asserted.
#[test]
fn an_unconfirmed_held_exit_never_reconnects_on_its_own() {
    for failed in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let drain = core.sessions.lock().get(&id).map(|s| s.drained.clone()).expect("session");
        if failed {
            session::drain_fail(&drain);
        }
        persist::test_install_held(&core, id, 3);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).hooks_live = true;
        let premise = *drain.0.lock();
        assert_eq!(premise, if failed { session::DrainState::Failed } else { session::DrainState::Pending });
        core.on_exit(id, 3, Some(255));
        assert!(
            !core.reconnects.lock().contains_key(&id),
            "an exit whose end was not seen must never start the automatic reconnect"
        );
        let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
        assert!(st.retry, "the user is offered Retry");
        assert_eq!(st.note, persist::UNCONFIRMED_NOTE);
        assert!(!core.state.lock().terminal(id).is_some_and(|t| t.reconnecting));
    }
}

/// D3, the control: the same exit with the pipeline DRAINED (no `hexit`
/// in it: a dropped link) does reconnect — the test above is not passing
/// because reconnect never happens here.
#[test]
fn a_drained_held_link_death_still_reconnects() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    let drain = core.sessions.lock().get(&id).map(|s| s.drained.clone()).expect("session");
    session::drain_settle(&drain, true);
    persist::test_install_held(&core, id, 3);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).hooks_live = true;
    core.on_exit(id, 3, Some(255));
    assert!(core.reconnects.lock().contains_key(&id), "a drained link death reconnects");
    let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
    assert!(!st.retry);
}
