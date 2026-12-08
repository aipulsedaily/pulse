//! Round 3: deterministic production-path tests. First (D0) every lock
//! pair the daemon once acquired in both orders: each test HOLDS one lock
//! of the pair, runs the production path on another thread, ASSERTS the
//! premise (that path is actually blocked on the held lock), and proves the
//! other lock of the pair stays free the whole time — i.e. the path never
//! waits on the held lock while holding the other one (the cycle a
//! deadlock needs). Then the round's other invariants (D3 exit
//! classification, D4 upload ownership, D5 consent binding, D10
//! incarnations, E1-E3), each with its premise enforced and asserted. No
//! sleep stands in for a premise: each wait is a bounded poll on the
//! observable state.

use super::*;
use std::thread::JoinHandle;

use crate::protocol::{CtlBody, CtlRequest};

/// Every test here runs against a throwaway data dir — never the user's.
pub(crate) fn test_data_dir() -> std::path::PathBuf {
    // (One isolation for the whole test build: `state::data_dir` itself
    // never reaches the user's data dir in a test process.)
    crate::state::test_isolated_data_dir()
}

pub(super) fn test_core() -> Arc<Core> {
    let dir = test_data_dir();
    Arc::new(Core {
        state: Mutex::new(SharedState::default()),
        // K8: each test core saves to its own file (keyed test hooks).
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

/// A journal for `id` in the test data dir, with unsynced bytes (so a
/// certify really fsyncs).
pub(super) fn add_journal(core: &Core, id: Uuid) -> Arc<Mutex<Journal>> {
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
pub(super) fn add_session(core: &Core, id: Uuid, gen: u64) -> Arc<Mutex<Box<dyn Write + Send>>> {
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
        exit_gate: {
            let g = session::new_gate();
            session::resolve_gate(&g, session::Publication::Published);
            g
        },
    };
    session::register_exit(id, gen, session::new_drain());
    core.sessions.lock().insert(id, s);
    writer
}

/// Join `job`, failing (with `what`) if it does not finish within `secs` —
/// a bounded wait for an EVENT (its completion), never a sleep.
pub(super) fn join_within<T: Send + 'static>(job: JoinHandle<T>, secs: u64, what: &str) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(job.join());
    });
    match rx.recv_timeout(Duration::from_secs(secs)) {
        Ok(r) => r.expect("the job panicked"),
        Err(_) => panic!("{what}"),
    }
}

/// While `held` is held by this thread and `job` is running, `other` must
/// stay acquirable: `job` waits on `held` WITHOUT holding `other`. The
/// premise is DETERMINISTIC: `reached` fires when the production path is at
/// its contested point — right before it takes `held` (a `testpoint`).
fn assert_never_holds_while_waiting<T: Send + 'static, U>(
    held_name: &str,
    other_name: &str,
    other: &Mutex<U>,
    job: JoinHandle<T>,
    reached: std::sync::mpsc::Receiver<()>,
    release: impl FnOnce(),
) -> T {
    reached
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("premise: the production path never reached its `{held_name}` acquisition"));
    assert!(!job.is_finished(), "premise: parked on `{held_name}`");
    // At the contested point (and while it waits on `held`), `other` is
    // free — the path never holds it there.
    for _ in 0..50 {
        let free = other.try_lock().is_some();
        assert!(free, "the production path holds `{other_name}` while it waits on `{held_name}` — a lock-order inversion (deadlock with the opposite path)");
    }
    assert!(!job.is_finished(), "premise: still parked on `{held_name}`");
    release();
    join_within(job, 10, &format!("the production path never finished once `{held_name}` was released"))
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
        let reached = testpoint::arm_for("completion", id);
        let c2 = core.clone();
        let j2 = j.clone();
        let job = std::thread::spawn(move || if flush { c2.flush_journal(id, &j2) } else { c2.persist_certify(id) });
        assert_never_holds_while_waiting("completion", "journal", &j, job, reached, move || drop(comp));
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
        alive: AtomicBool::new(true), sock: None, token: None,
        scope: 0,
        self_session: None,
        proto: 15,
    });
    // The arming is set up to SUCCEED (G11): a hooked, completion-capable
    // bash at a prompt, output quiet — so the test covers the whole path,
    // through to `CompGate::Arm`.
    add_ssh_terminal(&core, id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).hooks_live = true;
    if let Some(term) = core.sessions.lock().get(&id).map(|s| s.term.clone()) {
        ImmediateProcessor::new().advance(&mut *term.lock(), b"u@h:~$ ");
    }
    let len = j.lock().absolute_len();
    core.test_comp_ready(id, len);
    let held = j.lock();
    let reached = testpoint::arm_for("journal", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.comp_arm(&client, id, "/etc", Instant::now()));
    let verdict = assert_never_holds_while_waiting("journal", "completion", &core.completion, job, reached, move || drop(held));
    assert_eq!(verdict, completion::CompGate::Arm, "the arming reached Arm (the path under test ran to its end)");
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
    let reached = testpoint::arm_for("writer", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.inband_write_owned(id, 7, &tok, b"\r"));
    assert_never_holds_while_waiting("writer", "sessions", &core.sessions, job, reached, move || drop(w));
    persist::test_end_upload(id);
}


/// A plain Pulse ssh terminal (auto-reconnect on) in the test state.
pub(super) fn add_ssh_terminal(core: &Core, id: Uuid) {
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
        stays_exited_ms: None,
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
    for (failed, supervised) in [(false, false), (true, false), (false, true)] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let drain = session::exit_drain(id).expect("session");
        if failed {
            // The reader died; the ingest then ends cleanly with what it
            // had (the production order): the pipeline stays FAILED.
            session::drain_fail(&drain);
            session::drain_settle(&drain, true);
        }
        if supervised {
            // This spawn WAS a reconnect attempt being watched.
            reconnect::test_watch(&core, id);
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
    let drain = session::exit_drain(id).expect("session");
    session::drain_settle(&drain, true);
    persist::test_install_held(&core, id, 3);
    // No hook was seen since the reattach (premise): the attach itself
    // proved the link authenticates without interaction.
    let live = core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).hooks_live;
    assert!(!live, "premise: no live hook");
    core.on_exit(id, 3, Some(255));
    assert!(core.reconnects.lock().contains_key(&id), "a drained link death of an attached held spawn reconnects");
    let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
    assert!(!st.retry);
}


/// D4: an upload stream write requested while its remote shell was still
/// in front, but reaching the writer after the shell RETIRED (the ssh fell
/// back to the local shell), writes nothing — the ownership verdict is
/// taken under the writer, after the retirement. The interleaving is
/// enforced: the writer is held, the write is parked on it (asserted), the
/// shell retires, then the writer is released.
#[test]
fn an_upload_never_writes_once_its_shell_retired() {
    let core = test_core();
    let id = Uuid::new_v4();
    let writer = add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    // Control: while its shell is in front, the stream writes.
    assert!(core.inband_write_owned(id, 7, &tok, b"#AAAA\r"), "control: the owning upload writes");
    let w = writer.lock();
    let reached = testpoint::arm_for("writer", id);
    let c2 = core.clone();
    let t2 = tok.clone();
    let job = std::thread::spawn(move || c2.inband_write_owned(id, 7, &t2, b"#AAAA\r"));
    reached.recv_timeout(Duration::from_secs(10)).expect("premise: the write reached the writer it is parked on");
    // The ssh ended: the local prompt's hook retires the depth-1 shell.
    core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
    drop(w);
    assert!(!job.join().expect("job"), "a write decided after the shell retired must write nothing");
    persist::test_end_upload(id);
}

/// D4: the episode's ssh client is gone (the tty belongs to the local
/// shell again, before its prompt said so): nothing is written.
#[test]
fn an_upload_never_writes_once_its_ssh_is_gone() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    // Premise: the shell's root is a real process with no ssh.exe below it.
    let me = std::process::id();
    assert!(persist::ssh_transport_pids(me).is_empty(), "premise: no ssh.exe below this process");
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.root_pid = Some(me);
    }
    // G5: an upload that started with NO Win32 ssh.exe below the shell (a
    // WSL tab, a wrapper or MSYS ssh) is not judged by process: it writes.
    assert!(core.inband_write_owned(id, 7, &tok, b"#AAAA\r"), "a WSL-family transport is never taken for dead");
    // One that started over an ssh.exe which is no longer there: dead.
    persist::test_set_upload_dead(id);
    assert!(!core.inband_write_owned(id, 7, &tok, b"#AAAA\r"), "the episode's own ssh is gone: nothing written");
    persist::test_end_upload(id);
}

/// D4 (N3-4): an upload step whose payload can never be armed ends the
/// upload at once (its input hold would otherwise swallow keystrokes for
/// 150 s).
#[test]
fn an_upload_step_that_cannot_be_armed_ends_the_upload() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    let _tok = persist::test_start_upload(id, 7, "T1");
    persist::test_upload_to_arch(id);
    let too_long = format!("echo {}", "x".repeat(bootstrap::NESTED_LINE_MAX * 2));
    core.inband_inject(id, 1, &too_long, "T1".into());
    assert!(!persist::test_upload_present(id), "the upload (and its input hold) ended");
}

/// D4 (N3-4): a late payload stopped before it ran releases its kill
/// phase and the pending promotion (which holds the chain re-establish
/// back) — on cancellation, and on the spawn's teardown.
#[test]
fn a_stopped_late_payload_releases_its_kill_phase_and_promotion() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    persist::test_begin_kill_phase(id, 7);
    core.test_arm_guarded(id, 7);
    assert_eq!(persist::test_kill_phase_state(id), (true, true), "premise");
    core.cancel_nesthook(id, "the user typed at the nested prompt");
    assert_eq!(persist::test_kill_phase_state(id), (false, false), "released on cancel");
    // Teardown of the spawn (no injection in flight at all).
    persist::test_begin_kill_phase(id, 7);
    core.inband_on_teardown(id, Some(7));
    assert_eq!(persist::test_kill_phase_state(id), (false, false), "released on teardown");
    // A stale teardown (an older spawn) leaves the live spawn's alone.
    persist::test_begin_kill_phase(id, 7);
    core.inband_on_teardown(id, Some(6));
    assert_eq!(persist::test_kill_phase_state(id), (true, true), "a stale exit touches nothing");
}


/// One controller request through the real `handle_ctl`, with the master
/// scope; the reply body.
fn ctl_call(core: &Arc<Core>, req: CtlRequest) -> CtlBody {
    let (tx, rx) = sync_channel(64);
    let client = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto: 16 });
    core.handle_ctl(&client, 1, req);
    for f in rx.try_iter() {
        if let Ok(D2C::Ctl { body, .. }) = crate::protocol::read_frame::<_, D2C>(&mut &f[..]) {
            return body;
        }
    }
    panic!("no controller reply");
}

fn ctl_run(core: &Arc<Core>, id: Uuid) -> CtlBody {
    ctl_call(core, CtlRequest::Run { id, cmd: "echo hi".into(), force: false, force_self: false, wait: None })
}

/// A GUI client of protocol `proto` (full scope).
fn gui_client(proto: u32) -> Arc<ClientConn> {
    let (tx, _rx) = sync_channel(64);
    Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto })
}

/// A pwsh tab whose typed ssh in front is `opener`.
pub(super) fn add_typed_tab(core: &Core, id: Uuid, opener: &str) {
    add_ssh_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.program = "pwsh.exe".into();
        t.args.clear();
        t.nested_chain = Some(crate::state::NestedChain { cmds: vec![opener.to_string()], ..Default::default() });
    }
}

fn set_opener(core: &Core, id: Uuid, opener: &str) {
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.nested_chain = Some(crate::state::NestedChain { cmds: vec![opener.to_string()], ..Default::default() });
    }
}

fn shown_nonce(core: &Core, id: Uuid) -> u64 {
    core.state.lock().terminal(id).and_then(|t| t.persist.as_ref()).map_or(0, |p| p.ask_nonce)
}

/// D5: consent is bound to the TRANSPORT it was asked about, through the
/// question's nonce — two transports sharing one destination string
/// (`-p A u@localhost` / `-p B u@localhost`) never answer for each other;
/// an answer to an earlier question, or after the episode was torn down,
/// records nothing; only the pending question's own answer does, and only
/// for its own transport.
#[test]
fn consent_binds_to_the_question_and_its_transport() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (pa, pb) = (20000 + (id.as_u128() % 20000) as u32, 40000 + (id.as_u128() % 20000) as u32);
    let (oa, ob) = (format!("ssh -p {pa} u@localhost"), format!("ssh -p {pb} u@localhost"));
    let (ka, kb) = (
        persist::host_key("ssh", &["-p".into(), pa.to_string(), "u@localhost".into()]),
        persist::host_key("ssh", &["-p".into(), pb.to_string(), "u@localhost".into()]),
    );
    add_typed_tab(&core, id, &oa);
    add_session(&core, id, 5);
    core.persist_ask(id, "u@localhost", &ka, true);
    let n1 = shown_nonce(&core, id);
    assert_ne!(n1, 0, "the question carries a nonce");
    // The tab is on the OTHER transport to the same destination now.
    set_opener(&core, id, &ob);
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), Some(n1)).is_err(), "A's answer never lands on B");
    assert_eq!((persist::consent_get(&ka), persist::consent_get(&kb)), (None, None), "nothing recorded");
    assert_eq!(shown_nonce(&core, id), 0, "a question that no longer describes the ssh in front is withdrawn");
    // B's own question; an answer carrying A's (earlier) nonce is refused.
    core.persist_ask(id, "u@localhost", &kb, false);
    let n2 = shown_nonce(&core, id);
    assert_ne!(n2, n1);
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), Some(n1)).is_err(), "an earlier question's answer");
    assert_eq!(persist::consent_get(&kb), None);
    // The legacy (proto-15) answer names no question: refused, nothing recorded.
    core.handle_message(&gui_client(15), C2D::PersistHostConsent { id, allow: true });
    assert_eq!(persist::consent_get(&kb), None, "the legacy answer is refused");
    // The real answer, through the GUI's own frame.
    core.handle_message(&gui_client(16), C2D::PersistHostAnswer { id, allow: true, host: "u@localhost".into(), nonce: n2 });
    assert_eq!(persist::consent_get(&kb), Some(true), "B's own answer is recorded for B");
    assert_eq!(persist::consent_get(&ka), None, "and only for B");
    assert_eq!(shown_nonce(&core, id), 0, "answered");
    // Teardown withdraws a pending question: a late answer records nothing.
    set_opener(&core, id, &oa);
    core.persist_ask(id, "u@localhost", &ka, true);
    let n3 = shown_nonce(&core, id);
    core.inband_on_teardown(id, Some(5));
    assert_eq!(shown_nonce(&core, id), 0, "the spawn's teardown withdraws its question");
    assert!(core.persist_set_host_consent(id, false, Some("u@localhost"), Some(n3)).is_err());
    assert_eq!(persist::consent_get(&ka), None);
    // Withdrawing (pulse-ctl, no question) only ever takes persistence away
    // — from the transport in front, never another.
    assert!(core.persist_set_host_consent(id, true, None, None).is_err(), "an Allow always needs its question");
    assert!(core.persist_set_host_consent(id, false, None, None).is_ok());
    assert_eq!((persist::consent_get(&ka), persist::consent_get(&kb)), (Some(false), Some(true)));
}


/// D10: a new incarnation whose attach was never seen (the link or Pulse
/// died between the holder's creation and its `hattach`) is REUSED — same
/// remote id, same secret — by the next launch, through the checkpoint
/// file as the launch saves it before spawning; Kill/Delete target it; it
/// is replaced by a fresh one only once it settled (ended / killed).
#[test]
fn an_unsettled_incarnation_is_reused_until_it_settles() {
    test_data_dir();
    let fid = Uuid::new_v4();
    let mut f = persist::PersistFile::default();
    let (a, live) = f.next_incarnation(fid);
    assert!(!live);
    f.secret = "ab".repeat(32);
    f.save(fid);
    // Premise: Pulse died before any attach — the file on disk is all
    // that is left, never marked live.
    let mut g = persist::PersistFile::load(fid);
    assert!(!g.session_live && g.pending, "premise: unsettled on disk");
    let (b, live) = g.next_incarnation(fid);
    assert_eq!((b, live), (a, false), "the same remote id again (create-or-attach)");
    assert_eq!(g.secret, "ab".repeat(32), "with the same secret: it can attach if it exists");
    assert!(persist::end_targets(&g), "Kill/Delete reach an unsettled incarnation");
    // It ended (hexit / an acknowledged kill): the next one is new.
    g.session_live = false;
    g.pending = false;
    let (c, _) = g.next_incarnation(fid);
    assert_ne!(c, a, "a settled incarnation is never reused");
    assert!(g.secret.is_empty(), "a new incarnation gets its own secret");
    persist::PersistFile::delete(fid);
}


/// E1: "attached elsewhere" offers Retry on a Pulse ssh terminal (a
/// restart reattaches here) — and never on a typed ssh, which lives in
/// the user's own shell (Pulse never types it again). Through the real
/// holder-verb path, with the spawn's own holder token.
#[test]
fn taken_over_sessions_offer_retry_only_where_pulse_can_reattach() {
    for typed in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        persist::test_install_held(&core, id, 4);
        if typed {
            persist::test_make_typed(&core, id);
        }
        let ev = blocks::BlockEvent {
            token: persist::test_htok(&core, id),
            verb: blocks::HookVerb::Holder { verb: "hkick".into(), json: br#"{"by":"laptop"}"#.to_vec() },
            offset_in_chunk: 0,
        };
        core.on_holder_event(id, 4, persist::HolderAt { abs: 0, alt: false }, &ev);
        let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
        assert!(st.elsewhere, "premise: the takeover was taken (typed={typed})");
        assert_eq!(st.retry, !typed, "Retry exactly where a restart reattaches (typed={typed})");
        // A restart's new attach clears it.
        if !typed {
            core.persist_install(id, 5, persist::test_plan(id), 0);
            let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
            assert!(!st.retry && !st.elsewhere, "the reattach ends the offer");
        }
    }
}

/// E2/E3: an orphan THIS PC made (checkpoint lost, secret kept) is
/// adoptable — the new terminal's checkpoint names that very session as
/// live with its own secret, so the launch reattaches IT (never a new
/// incarnation); an orphan of another PC, one made over another transport,
/// or one a terminal here owns, is not.
#[test]
fn only_this_pcs_orphans_are_adopted_and_into_their_own_session() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let key = persist::host_key("ssh", &["u@h".to_string()]);
    let (mine, foreign, other_transport) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    persist::vault_put(mine, &"cd".repeat(32), &key);
    persist::vault_put(other_transport, &"ef".repeat(32), &persist::host_key("ssh", &["-p".into(), "2".into(), "u@h".into()]));
    let (spec, mut file) = core.persist_adopt_plan(id, &mine.to_string()).expect("adoptable");
    assert_eq!((spec.program.as_str(), spec.args.clone()), ("ssh", vec!["u@h".to_string()]), "the same transport");
    assert_eq!(file.next_incarnation(Uuid::new_v4()), (mine, true), "the launch reattaches the orphan itself");
    assert_eq!(file.secret, "cd".repeat(32));
    assert!(core.persist_adopt_plan(id, &foreign.to_string()).is_err(), "another PC's session: end only");
    assert!(core.persist_adopt_plan(id, &other_transport.to_string()).is_err(), "never across transports");
    // Owned by a terminal here: open that one instead.
    persist::PersistFile { v: 1, hold_id: Some(mine), secret: "cd".repeat(32), session_live: true, ..Default::default() }.save(id);
    assert!(core.persist_adopt_plan(id, &mine.to_string()).is_err(), "owned sessions are not adopted twice");
    // D11: the kept secrets (and a checkpoint) are owner-only on disk.
    #[cfg(windows)]
    for f in [crate::state::data_dir().join("holder-secrets.json"), crate::state::journals_dir().join(format!("{id}.remote.json"))] {
        let sddl = privfile::dacl_sddl(&f).expect("dacl");
        let me = privfile::current_user_sid().expect("sid");
        assert!(sddl.starts_with("D:P"), "protected: {sddl}");
        // Compared as SIDs, never as SDDL text (the built-in Administrator
        // is `LA` there).
        let who = privfile::dacl_trustees(&f).expect("trustees");
        assert_eq!(privfile::owner_only(&who, &me), Ok(()), "{sddl} {who:?}");
    }
    persist::PersistFile::delete(id);
    // The list marks exactly the adoptable one.
    let lines = vec![
        format!("{{\"id\":\"{mine}\",\"attached\":false}}"),
        format!("{{\"id\":\"{foreign}\",\"attached\":false}}"),
    ];
    let list = persist::classify_sessions(&lines, &HashMap::new(), |s| persist::vault_secret(s, &key).is_some());
    assert_eq!(list.iter().map(|s| s.adoptable).collect::<Vec<_>>(), vec![true, false]);
}

/// J11: listing → classification → prune. A listing whose enumeration
/// failed (the holder's `incomplete` record) or whose session liveness was
/// unknown never drops a kept secret, however old; only a complete listing
/// that does not have it does (control).
#[test]
fn an_incomplete_listing_never_prunes_a_kept_secret() {
    test_data_dir();
    let key = format!("ssh\u{1f}j11-{}", Uuid::new_v4());
    let gone = Uuid::new_v4();
    persist::vault_put(gone, &"ef".repeat(32), &key);
    let later = now_ms() + 3_600_000;
    let none = HashSet::new();
    let cases: Vec<Vec<String>> = vec![
        vec![r#"{"incomplete":"the runtime directory could not be read: Permission denied"}"#.to_string()],
        vec![format!(r#"{{"id":"{}","unknown":true}}"#, Uuid::new_v4()), r#"{"incomplete":"x: Permission denied"}"#.to_string()],
    ];
    for lines in cases {
        let list = persist::classify_sessions(&lines, &HashMap::new(), |_| false);
        assert!(list.is_empty(), "premise: nothing classified as a session");
        assert!(!persist::vault_after_listing(&key, &lines, &list, &none, later), "an incomplete listing prunes nothing");
        assert!(persist::vault_secret(gone, &key).is_some(), "the kept secret survives an incomplete listing: {lines:?}");
    }
    // K10: a line that cannot be read fails CLOSED (incomplete), as does
    // a non-object line — never "complete".
    for garbage in [r#"{"id":"abc","attach"#, "not json", "[1,2]"] {
        let lines = vec![garbage.to_string()];
        assert!(persist::listing_incomplete(&lines).is_some(), "{garbage:?} makes the listing incomplete");
        assert!(!persist::vault_after_listing(&key, &lines, &[], &none, later), "{garbage:?} prunes nothing");
        assert!(persist::vault_secret(gone, &key).is_some());
    }
    // K10: the caller is told (the dialog, the orphan scan's retry).
    let inc = persist::RemoteListing { host: "h".into(), list: vec![], incomplete: "x: Permission denied".into() };
    assert!(!persist::orphan_scan_settled::<()>(&Ok(inc)), "an incomplete listing leaves the orphan scan to the next attach");
    assert!(!persist::orphan_scan_settled::<()>(&Err(())), "a failed one too");
    let full = persist::RemoteListing { host: "h".into(), list: vec![], incomplete: String::new() };
    assert!(persist::orphan_scan_settled::<()>(&Ok(full)), "control: a complete listing settles it");
    // Control: a complete listing without it drops it.
    let complete: Vec<String> = Vec::new();
    assert!(persist::vault_after_listing(&key, &complete, &[], &none, later));
    assert!(persist::vault_secret(gone, &key).is_none(), "a complete listing without it drops it");
}

/// M6: the side lane's RAW stdout, malformed every way it can be, through
/// the whole path — parse (`ls_lines`) → listing (`remote_listing`: prune,
/// the dialog's list) → the orphan scan's retry. Nothing malformed is ever
/// an authoritative list: no marker is an error; a line after it that is
/// not a session record, a record without a usable id, a truncated line —
/// each makes the listing incomplete: the kept secret survives, the dialog
/// is told, the scan looks again. Control: a banner before the marker and
/// a well-formed listing without the session — complete, pruned.
#[test]
fn malformed_ls_output_is_never_an_authoritative_list() {
    test_data_dir();
    let key = format!("ssh\u{1f}m6-{}", Uuid::new_v4());
    let gone = Uuid::new_v4();
    let other = Uuid::new_v4();
    let later = now_ms() + 3_600_000;
    let mark = persist::LS_MARK;
    // The marker survives the shell that prints it: `echo <mark>` prints
    // exactly the mark only when it is a plain word (R8's `#pulse-ls` was a
    // comment to sh — `echo` printed an empty line; the probes found it).
    assert!(
        !mark.is_empty() && mark.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && !mark.starts_with('-'),
        "the marker is a plain shell word: {mark:?}"
    );
    assert!(persist::ls_try("eba6ee0c157d").contains(&format!("{{ echo {mark}; exec \"$h\" ls; }}")), "printed right before the listing");
    for raw in ["", "Welcome to host\n", "NOHOLD\n"] {
        assert!(persist::ls_lines(raw).is_err(), "{raw:?}: no listing is an error, never an empty one");
    }
    let malformed = [
        format!("{mark}\n{{\"id\":\"{other}\",\"attached\":false}}\nsome stray output\n"),
        format!("{mark}\n{{\"attached\":false}}\n"),
        format!("{mark}\n{{\"id\":\"not-a-session\",\"attached\":false}}\n"),
        format!("{mark}\n{{\"id\":\"{other}\",\"attac"),
    ];
    for raw in &malformed {
        persist::vault_put(gone, &"ef".repeat(32), &key);
        let lines = persist::ls_lines(raw).expect("premise: the listing started");
        let l = persist::remote_listing("h".into(), &key, &lines, &HashMap::new(), |_| true, later);
        assert!(!l.incomplete.is_empty(), "{raw:?}: incomplete (the dialog says so)");
        assert!(persist::vault_secret(gone, &key).is_some(), "{raw:?}: the kept secret survives");
        assert!(l.list.iter().all(|s| Uuid::parse_str(&s.session).is_ok()), "{raw:?}: the dialog lists no unusable session");
        assert!(!persist::orphan_scan_settled::<()>(&Ok(l)), "{raw:?}: the orphan scan looks again");
    }
    // Control: a banner, then a well-formed listing that does not have it.
    let raw = format!("Welcome to host\n{mark}\n{{\"id\":\"{other}\",\"attached\":false}}\n");
    let lines = persist::ls_lines(&raw).expect("listing");
    assert_eq!(lines.len(), 1, "the banner is not the listing");
    let l = persist::remote_listing("h".into(), &key, &lines, &HashMap::new(), |_| true, later);
    assert!(l.incomplete.is_empty(), "control: complete ({})", l.incomplete);
    assert_eq!(l.list.len(), 1);
    assert!(persist::vault_secret(gone, &key).is_none(), "control: a complete listing without it drops it");
    assert!(persist::orphan_scan_settled::<()>(&Ok(l)));
}

/// E3: an orphan is surfaced ONCE — a later scan of the same host does not
/// raise it again.
#[test]
fn an_orphan_is_surfaced_once() {
    test_data_dir();
    let o = Uuid::new_v4();
    // R13 (integration): an orphan is a KEPT session — its secret is in the
    // vault. Without it, a concurrent test's listing prune (`vault_prune`
    // keeps `noted` only for kept sessions) dropped `o` between the two
    // notes, and it was surfaced again (~1 in 25 parallel runs). Kept under
    // a host key of its own, inside the prune's grace window, as a real
    // orphan's secret is.
    persist::vault_put(o, &"ab".repeat(32), &format!("probe-orphan-{o}"));
    assert_eq!(persist::test_vault_note(&[o]), 1);
    // What a parallel test's (or another host's) complete listing does in
    // between — deterministically, here: it prunes `noted` to kept sessions.
    assert!(persist::vault_after_listing(&format!("another-host-{o}"), &[], &[], &HashSet::new(), now_ms()));
    assert_eq!(persist::test_vault_note(&[o]), 0, "already surfaced");
}


/// D8 (R3-3): a reattach to the SAME holder instance restores the shells'
/// tokens from the checkpoint even when there is no splice point (a gapped
/// image, no checkpoint mark) — the restarted daemon's fresh tokens never
/// win over the reattached shells' own. Through the real hattach path.
#[test]
fn same_instance_tokens_survive_a_gapped_reattach() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 6);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 6);
    persist::test_edit_file(&core, id, |f| {
        f.inst = "i1".into();
        f.outer_token = "TOKOLD".into();
        f.nested_tokens = vec!["NESTOLD".into()];
    });
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("TOKNEW".into(), vec![], false);
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":false,"since_bytes":0,"hooks":0,"gap":true,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":false}"#;
    let ev = blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    };
    core.on_holder_event(id, 6, persist::HolderAt { abs: 0, alt: false }, &ev);
    let (outer, nested) = core.blocks.lock().get(&id).map(|s| s.tokens()).expect("store");
    assert_eq!((outer.as_str(), nested), ("TOKOLD", vec!["NESTOLD".to_string()]), "the reattached instance's own tokens win");
}


/// D2 (field-found by held_cut_before_checkpoint): a reattach that asked
/// for no mark (none was ever published) gets the session's WHOLE hook
/// past re-delivered. The live shells' identity came from the checkpoint;
/// an old OUTER prompt replayed from that past must not retire the live
/// root shell (whose hooks would then be rejected). Premise asserted: the
/// checkpoint has no mark, and the replayed outer prompt really is the
/// outer shell's (its token is accepted outside the window).
#[test]
fn a_markless_reattach_does_not_replay_the_past_into_the_live_shells() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 6);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 6);
    persist::test_edit_file(&core, id, |f| {
        f.inst = "i1".into();
        f.mark = None;
        f.outer_token = "TOKOLD".into();
        f.nested_tokens = vec!["NESTOLD".into()];
    });
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":false,"since_bytes":0,"hooks":3,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    let attach = blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    };
    core.on_holder_event(id, 6, persist::HolderAt { abs: 0, alt: false }, &attach);
    assert!(core.persist_replaying(id), "premise: the re-delivery window is open");
    let old_outer_prompt = || blocks::BlockEvent {
        token: "TOKOLD".into(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/home/tester".into(), native: None },
        offset_in_chunk: 0,
    };
    core.on_block_event(id, 10, old_outer_prompt());
    let (outer, nested) = core.blocks.lock().get(&id).map(|s| s.tokens()).expect("store");
    assert_eq!((outer.as_str(), nested), ("TOKOLD", vec!["NESTOLD".to_string()]), "the live root shell is still registered");
}


/// D4 (field-found by inband_ssh_death): the stream is flow-controlled by
/// the host reader's acknowledgements — at most INBAND_WINDOW lines in
/// flight — so an ssh death leaves at most that much queued for the local
/// shell. The acknowledgement path is the real holder-verb path (the
/// upload's own token; a foreign token counts nothing).
#[test]
fn the_upload_stream_never_runs_ahead_of_the_hosts_acknowledgements() {
    use persist::{inband_window_open, INBAND_ACK_EVERY, INBAND_WINDOW};
    assert!(inband_window_open(INBAND_WINDOW - 1, 0) && !inband_window_open(INBAND_WINDOW, 0));
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    let tok = persist::test_start_upload(id, 7, "T1");
    let ack = |token: &str| blocks::BlockEvent {
        token: token.into(),
        verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: br#"{"kind":"ack","text":""}"#.to_vec() },
        offset_in_chunk: 0,
    };
    persist::test_upload_sent(id, Some(INBAND_ACK_EVERY * 5));
    core.on_holder_event(id, 7, persist::HolderAt { abs: 0, alt: false }, &ack("0000000000000000"));
    assert_eq!(persist::test_upload_acked(id), Some(0), "a foreign token acknowledges nothing");
    core.on_holder_event(id, 7, persist::HolderAt { abs: 0, alt: false }, &ack(&tok));
    assert_eq!(persist::test_upload_acked(id), Some(INBAND_ACK_EVERY));
    assert!(inband_window_open(INBAND_ACK_EVERY + INBAND_WINDOW - 1, INBAND_ACK_EVERY));
    let script = bootstrap::inband_upload_script("0123456789abcdef", "abababababab", &"ab".repeat(32));
    assert!(script.contains("awk -v t=0123456789abcdef") && script.contains("NR % 8 == 0"), "the host's reader acknowledges");
    persist::test_end_upload(id);
}


/// G1: an unsettled incarnation reused by the next launch keeps its hook
/// identity. Production path: plan → install → (link dies before hattach)
/// → plan → install → hattach{created:false}. R15 (B2): the second
/// launch's rc carries its OWN token; the FIRST launch's recorded token is
/// its attach candidate — the reattach commits exactly that token, and
/// nothing a fresh shell would need (the chain re-establish, notices) is
/// typed into the live session.
#[test]
fn a_reused_unsettled_incarnation_keeps_its_creation_token() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_journal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    // Launch 1: a new incarnation, its token recorded before the spawn.
    let mut p1 = core.persist_plan(id, &meta).expect("held");
    assert!(!p1.expect_reattach && !p1.reused_pending);
    let on_disk = persist::PersistFile::load(id);
    assert!(on_disk.pending && on_disk.pending_token == p1.rc_token, "premise: recorded before the spawn");
    let (hold1, tok1) = (p1.spawn.id, p1.rc_token.clone());
    p1.staged.rotation = Some((tok1.clone(), 0));
    core.persist_install(id, 1, p1, 0);
    // The link dies before any hattach: the runtime goes, the file stays.
    core.persist.lock().remove(&id);
    // Launch 2 reuses it — launch 1's token is its attach candidate, never
    // its own rc token (R15 B2).
    let mut p2 = core.persist_plan(id, &meta).expect("held");
    assert_eq!((p2.spawn.id, p2.reused_pending, p2.attach_tokens.clone()), (hold1, true, vec![tok1.clone()]));
    assert_ne!(p2.rc_token, tok1, "every launch runs its own token");
    p2.staged.rotation = Some((p2.rc_token.clone(), 0));
    p2.staged.f2 = Some((vec!["sudo su".into()], None));
    p2.staged.notices = vec!["NOTICE".into()];
    add_session(&core, id, 2);
    core.persist_install(id, 2, p2, 0);
    // The holder of launch 1 existed: a created:false attach.
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i9","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    let ev = blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    };
    core.on_holder_event(id, 2, persist::HolderAt { abs: 0, alt: false }, &ev);
    let (outer, _) = core.blocks.lock().get(&id).map(|s| s.tokens()).expect("store");
    assert_eq!(outer, tok1, "the BlockStore accepts the live shell's creation token");
    assert!(!core.reestablish.lock().contains_key(&id), "nothing of a fresh shell is typed into the live session");
    let f = persist::PersistFile::load(id);
    assert!(f.session_live && !f.pending && f.pending_token.is_empty(), "the attach settled it");
    assert_eq!(f.outer_token, tok1, "J5: the creation token is the shell's recorded token (copied before it was cleared, one save)");
    persist::PersistFile::delete(id);
}

/// These tests drive `persist_plan`, which needs the holder binaries
/// embedded in the test build (CI builds them first; locally:
/// scripts/build-holder.ps1). A build without them FAILS here — never a
/// silent pass.
pub(super) fn require_embedded_holders(args: &[String]) {
    assert!(
        persist::test_host_ok("ssh", args),
        "no embedded holder in this test build: run scripts/build-holder.ps1 (CI builds them before cargo test)"
    );
}

/// J5: a NEW session's attach records its creation token as the shells'
/// token in the same save that clears the pending one — a power cut before
/// the shell's first hook still finds the token on disk.
#[test]
fn a_created_attach_records_the_creation_token() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_journal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let mut p = core.persist_plan(id, &meta).expect("held");
    let tok = p.rc_token.clone();
    p.staged.rotation = Some((tok.clone(), 0));
    add_session(&core, id, 1);
    core.persist_install(id, 1, p, 0);
    let json = br#"{"v":2,"created":true,"pid":1,"inst":"n1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 1, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    // No hook ever arrived (the power-cut window): the disk alone must carry it.
    let f = persist::PersistFile::load(id);
    assert!(f.session_live && f.pending_token.is_empty(), "premise: settled");
    assert_eq!(f.outer_token, tok, "the creation token is on disk before the shell's first hook");
    persist::PersistFile::delete(id);
}

/// J5: reattaching a LIVE session never falls back to an unheld shell when
/// the checkpoint cannot be rewritten (that would start a second shell
/// beside the live one); a launch that records a NEW incarnation does
/// require the save.
#[test]
fn a_failed_save_never_unholds_a_live_reattach() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let live = Uuid::new_v4();
    persist::PersistFile { v: 1, hold_id: Some(live), secret: "ab".repeat(32), session_live: true, outer_token: "T".into(), ..Default::default() }.save(id);
    let path = persist::test_checkpoint_path(id);
    privfile::test_fail_writes(&path, true);
    let plan = core.persist_plan(id, &meta);
    privfile::test_fail_writes(&path, false);
    let plan = plan.expect("a live session stays held when its checkpoint cannot be rewritten");
    assert!(plan.expect_reattach && plan.spawn.id == live, "it reattaches the live session");
    // Control: a new incarnation's record is required.
    persist::PersistFile::delete(id);
    privfile::test_fail_writes(&path, true);
    let fresh = core.persist_plan(id, &meta);
    privfile::test_fail_writes(&path, false);
    assert!(fresh.is_none(), "a new incarnation that could not be recorded is not held");
    persist::PersistFile::delete(id);
}

/// J5: upgrade skew — an older checkpoint's unsettled incarnation recorded
/// no creation token. It is still REUSED (its holder may exist) and never
/// treated as fresh: nothing a fresh shell needs (the chain) is typed into
/// it, and its unknown shell is not automated.
#[test]
fn an_old_unsettled_incarnation_without_a_token_is_never_treated_as_fresh() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_journal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let old = Uuid::new_v4();
    persist::PersistFile { v: 1, hold_id: Some(old), secret: "cd".repeat(32), pending: true, ..Default::default() }.save(id);
    let mut p = core.persist_plan(id, &meta).expect("held");
    assert!(p.reused_pending && p.spawn.id == old && !p.expect_reattach, "the unsettled incarnation is reused");
    p.staged.rotation = Some((p.rc_token.clone(), 0));
    p.staged.f2 = Some((vec!["sudo su".into()], None));
    add_session(&core, id, 2);
    core.persist_install(id, 2, p, 0);
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"o1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 2, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    assert!(!core.reestablish.lock().contains_key(&id), "nothing of a fresh shell is typed into the existing session");
    assert!(matches!(ctl_run(&core, id), CtlBody::Err { ref code, .. } if code == "hooks_unverified"), "its unknown shell is not automated");
    persist::PersistFile::delete(id);
}

/// J5: a nested shell's token is typed only once the held session's
/// checkpoint carries it — a failed write withdraws it and the injection
/// stands down (with the write succeeding, it arms).
#[test]
fn a_nested_token_is_never_typed_unless_its_checkpoint_carries_it() {
    for fail in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 4);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec![], true);
        let path = persist::test_checkpoint_path(id);
        privfile::test_fail_writes(&path, fail);
        core.arm_nesthook(id, "sudo su");
        privfile::test_fail_writes(&path, false);
        let (_, nested) = core.blocks.lock().get(&id).map(|s| s.tokens()).expect("store");
        let armed = core.nesthooks.lock().contains_key(&id);
        assert_eq!((armed, nested.len()), if fail { (false, 0) } else { (true, 1) }, "typed only with the token on disk (write failed: {fail})");
        // K3: a withdrawn token leaves the checkpoint's identity as well —
        // no later save or capture records a token that was never typed.
        assert_eq!(persist::test_file(&core, id).nested_tokens, nested, "the runtime's checkpoint matches the store (write failed: {fail})");
        if !fail {
            assert_eq!(persist::PersistFile::load(id).nested_tokens, nested, "premise of the control: the token is on disk");
        }
        persist::PersistFile::delete(id);
    }
}

/// J5: a typed promotion whose creation record cannot be written creates
/// nothing (no holder with an identity nobody recorded); with the record
/// written, it arms.
#[test]
fn a_typed_promotion_needs_its_creation_record() {
    for fail in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let port = 30000 + (id.as_u128() % 20000) as u32;
        let opener = format!("ssh -p {port} u@localhost");
        let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
        let key = persist::host_key("ssh", &args);
        require_embedded_holders(&args);
        add_typed_tab(&core, id, &opener);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        persist::test_ask_about_episode(&core, id, "u@localhost", &key);
        persist::test_hooked_bash(id, "T1");
        let path = persist::test_checkpoint_path(persist::typed_session_id(id, &key));
        privfile::test_fail_writes(&path, fail);
        assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer is valid");
        privfile::test_fail_writes(&path, false);
        let armed = persist::test_is_typed(&core, id);
        assert_eq!(armed, !fail, "promoted exactly when its creation was recorded (write failed: {fail})");
        persist::PersistFile::delete(persist::typed_session_id(id, &key));
    }
}


/// K2: a recovery (orphan adoption) whose record cannot be written creates
/// no terminal and launches nothing — its launch would plan without the
/// record and start a NEW session beside the one being recovered. Control:
/// with the record written, the terminal exists and launches.
#[test]
fn a_recovery_whose_record_cannot_be_written_creates_nothing() {
    for fail in [true, false] {
        let core = test_core();
        let spec = crate::state::NewTerminal {
            name: "recovered".into(),
            folder: None,
            kind: TermKind::Custom,
            program: "cmd.exe".into(),
            args: vec!["/d".into(), "/c".into(), "exit 0".into()],
            cwd: std::env::temp_dir(),
            already_launched: false,
            shell_cfg: None,
        };
        let prepped = Arc::new(Mutex::new(None));
        let p2 = prepped.clone();
        let r = core.create_terminal_inner_with(spec, move |nid| {
            *p2.lock() = Some(nid);
            if fail { Err("injected".into()) } else { Ok(()) }
        });
        let nid = prepped.lock().expect("premise: the record was attempted for the new terminal");
        let exists = core.state.lock().terminal(nid).is_some();
        let launched = core.state.lock().terminal(nid).is_some_and(|t| t.launched_once);
        if fail {
            assert!(r.is_err() && !exists && !launched, "nothing is created when its record cannot be written");
        } else {
            assert!(r.is_ok() && exists && launched, "control: recorded, it exists and launched");
        }
    }
}

/// K2: a REUSED unsettled incarnation (its holder may exist — its creation
/// ran the rc, possibly resuming claude) stays held when its checkpoint
/// cannot be rewritten: an unheld shell would be a second one beside it.
#[test]
fn a_failed_save_never_unholds_a_reused_unsettled_incarnation() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let old = Uuid::new_v4();
    persist::PersistFile { v: 1, hold_id: Some(old), secret: "ef".repeat(32), pending: true, pending_token: "P".into(), ..Default::default() }.save(id);
    let path = persist::test_checkpoint_path(id);
    privfile::test_fail_writes(&path, true);
    let plan = core.persist_plan(id, &meta);
    privfile::test_fail_writes(&path, false);
    let plan = plan.expect("an unsettled incarnation stays held when its checkpoint cannot be rewritten");
    assert!(plan.reused_pending && !plan.expect_reattach && plan.spawn.id == old, "it attaches the recorded unsettled incarnation");
    assert_eq!(plan.attach_tokens, vec!["P".to_string()], "the token its creation used is its attach candidate");
    assert_ne!(plan.rc_token, "P", "R15 (B2): never run again by this launch");
    persist::PersistFile::delete(id);
}

/// K2: a typed ssh whose held session is LIVE never falls back when its
/// checkpoint cannot be rewritten: the promotion goes ahead (reattaching
/// the live session) and the next chain step stays parked behind it —
/// never typed into the login shell. Control: a NEW typed session whose
/// record cannot be written is not created (and releases the chain).
#[test]
fn a_failed_save_never_abandons_a_live_typed_session() {
    for live in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let port = 30000 + (id.as_u128() % 20000) as u32;
        let opener = format!("ssh -p {port} u@localhost");
        let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
        let key = persist::host_key("ssh", &args);
        require_embedded_holders(&args);
        add_typed_tab(&core, id, &opener);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        let sid = persist::typed_session_id(id, &key);
        let held = Uuid::new_v4();
        if live {
            persist::PersistFile {
                v: 1,
                hold_id: Some(held),
                secret: "ab".repeat(32),
                session_live: true,
                typed_host: key.clone(),
                typed_token: "T0".into(),
                owner: Some(id),
                ..Default::default()
            }
            .save(sid);
        }
        persist::test_ask_about_episode(&core, id, "u@localhost", &key);
        persist::test_hooked_bash(id, "T1");
        let path = persist::test_checkpoint_path(sid);
        privfile::test_fail_writes(&path, true);
        assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer is valid");
        privfile::test_fail_writes(&path, false);
        let parked = matches!(core.nesthook_state(id), NestState::Pending);
        assert_eq!(persist::test_is_typed(&core, id), live, "promoted exactly when the session was already recorded (live: {live})");
        assert_eq!(parked, live, "the next chain step stays parked behind a live session's promotion (live: {live})");
        if live {
            assert_eq!(persist::test_hold_id(&core, id), Some(held), "it reattaches the live session");
        }
        persist::PersistFile::delete(sid);
    }
}

/// K12: a typed tab whose held session is recorded on disk (`verified`
/// as given), promoted through the real consent path, then attached by its
/// holder (`created` as given). Returns the typed session id.
fn typed_held_attach(core: &Arc<Core>, id: Uuid, verified: bool, created: bool) -> Uuid {
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
    let key = persist::host_key("ssh", &args);
    require_embedded_holders(&args);
    add_typed_tab(core, id, &opener);
    add_session(core, id, 5);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    // The LOCAL tab's shell is verified (its own hooks spoke).
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    let sid = persist::typed_session_id(id, &key);
    persist::PersistFile {
        v: 1,
        hold_id: Some(Uuid::new_v4()),
        secret: "ab".repeat(32),
        session_live: true,
        typed_host: key.clone(),
        typed_token: "T0".into(),
        nested_tokens: vec!["T0".into()],
        hooks_verified: verified,
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
    persist::test_ask_about_episode(core, id, "u@localhost", &key);
    persist::test_hooked_bash(id, "T1");
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer is valid");
    assert!(persist::test_is_typed(core, id), "premise: promoted");
    let json = format!(
        r#"{{"v":2,"created":{created},"pid":1,"inst":"o1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}}"#
    );
    core.on_holder_event(id, 5, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.into_bytes() },
        offset_in_chunk: 0,
    });
    assert_eq!(persist::test_attached(core, id), Some(created), "premise: the holder's attach was taken");
    sid
}

/// L (Neon 2 N7-8): a typed checkpoint left `pending` WITHOUT an identity
/// (a corrupt file: no hold id, no secret) is a brand-new incarnation — it
/// runs THIS episode's shell, and records this episode's token (R7 kept the
/// stale one: `fresh` looked at the flag, not at what was reused).
/// Control: a reused unsettled incarnation keeps its creation token.
#[test]
fn a_new_incarnation_records_its_episodes_token() {
    for corrupt in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let port = 30000 + (id.as_u128() % 20000) as u32;
        let opener = format!("ssh -p {port} u@localhost");
        let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
        let key = persist::host_key("ssh", &args);
        require_embedded_holders(&args);
        add_typed_tab(&core, id, &opener);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        let sid = persist::typed_session_id(id, &key);
        persist::PersistFile {
            v: 1,
            pending: true,
            hold_id: (!corrupt).then(Uuid::new_v4),
            secret: if corrupt { String::new() } else { "ab".repeat(32) },
            typed_host: key.clone(),
            typed_token: "STALE".into(),
            owner: Some(id),
            ..Default::default()
        }
        .save(sid);
        persist::test_ask_about_episode(&core, id, "u@localhost", &key);
        persist::test_hooked_bash(id, "T1");
        assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer is valid");
        assert!(persist::test_is_typed(&core, id), "premise: promoted");
        let recorded = persist::PersistFile::load(sid).typed_token;
        if corrupt {
            assert_ne!(recorded, "STALE", "a new incarnation records this episode's token");
            assert!(!recorded.is_empty());
        } else {
            assert_eq!(recorded, "STALE", "control: a reused unsettled incarnation keeps its creation token");
        }
        persist::PersistFile::delete(sid);
    }
}

/// K6: a typed tab whose held session (same instance, tokens known) is
/// REATTACHED markless with an incomplete image — its splice does not run.
fn typed_held_markless_attach(core: &Arc<Core>, id: Uuid) -> Uuid {
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
    let key = persist::host_key("ssh", &args);
    require_embedded_holders(&args);
    add_typed_tab(core, id, &opener);
    add_session(core, id, 5);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    let sid = persist::typed_session_id(id, &key);
    persist::PersistFile {
        v: 1,
        hold_id: Some(Uuid::new_v4()),
        secret: "ab".repeat(32),
        session_live: true,
        typed_host: key.clone(),
        typed_token: "T0".into(),
        nested_tokens: vec!["T0".into()],
        outer_token: "OUT".into(),
        inst: "o1".into(),
        hooks_verified: true,
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
    persist::test_ask_about_episode(core, id, "u@localhost", &key);
    persist::test_hooked_bash(id, "T1");
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer is valid");
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"o1","since_found":false,"since_bytes":0,"hooks":3,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":false}"#;
    core.on_holder_event(id, 5, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    sid
}

/// K12: a typed REATTACH never un-verifies the LOCAL tab (its own shell
/// spoke; R6 cleared its liveness for the whole tab when the held subtree
/// was unverified — local `pulse-ctl run` refused until a hook fired) —
/// and the held subtree is verified by ITS shells' hooks, never the tab's.
#[test]
fn a_typed_reattach_scopes_verification_to_its_subtree() {
    let core = test_core();
    let id = Uuid::new_v4();
    let sid = typed_held_attach(&core, id, false, false);
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.hooks_live), "the local tab stays verified");
    // The tab's liveness is not the subtree's: nothing verifies it yet.
    core.persist_sync_held(id);
    assert!(!persist::test_file(&core, id).hooks_verified, "the held subtree is not verified by the local tab's hooks");
    // The subtree's own shell speaks: now it is.
    let deep = core.blocks.lock().get(&id).map(|s| s.tokens().1).unwrap_or_default();
    let tok = deep.last().cloned().expect("premise: the subtree's token is restored");
    assert!(core.blocks.lock().get_mut(&id).and_then(|s| s.classify_token(&tok)).is_some(), "premise: its hook is accepted");
    core.persist_sync_held(id);
    assert!(persist::test_file(&core, id).hooks_verified, "its own hook verifies the subtree");
    persist::PersistFile::delete(sid);
}

fn ctl_wait_prompt(core: &Arc<Core>, id: Uuid) -> CtlBody {
    ctl_call(core, CtlRequest::Wait { id, cond: crate::protocol::WaitCond::Prompt, timeout_ms: 1 })
}

/// M7: every automation gate asks whether the shell IN FRONT is verified by
/// its own hooks — completion arming, `run` and `wait --prompt`. A verified
/// local tab with an UNVERIFIED nested shell in front (a typed subtree whose
/// hooks never spoke) is not automated: R7 asked the tab's own `hooks_live`
/// and typed into the nested shell. Control: that shell's own hook — all
/// three pass the verification gate.
#[test]
fn automation_asks_the_shell_in_front() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (tx, _rx) = sync_channel(16);
    let client = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: 0, self_session: None, proto: 15 });
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    add_journal(&core, id);
    let epoch = {
        let mut map = core.blocks.lock();
        let s = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
        s.rotate("OUT".into());
        s.restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        s.unverify_from(1);
        assert!(s.hooks_live && s.nested_depth() == 1, "premise: a verified tab, one nested shell in front");
        s.epoch
    };
    if let Some(term) = core.sessions.lock().get(&id).map(|s| s.term.clone()) {
        ImmediateProcessor::new().advance(&mut *term.lock(), b"u@h:~$ ");
    }
    core.comp_restore(id, epoch, 1, &[(1, "bash".into(), true)]);
    let len = core.journal(id).map(|j| j.lock().absolute_len()).unwrap_or(0);
    core.test_comp_quiet(id, len);
    let unverified = |b: &CtlBody| matches!(b, CtlBody::Err { code, .. } if code == "hooks_unverified");
    assert_ne!(core.comp_arm(&client, id, "/etc", Instant::now()), completion::CompGate::Arm, "completion never arms into an unverified shell in front");
    let run = ctl_run(&core, id);
    assert!(unverified(&run), "run is refused: {run:?}");
    let wait = ctl_wait_prompt(&core, id);
    assert!(unverified(&wait), "wait --prompt is refused: {wait:?}");
    // Control: the nested shell's own hook.
    assert!(core.blocks.lock().get_mut(&id).and_then(|s| s.classify_token("T1")).is_some(), "premise: its hook is accepted");
    assert_eq!(core.comp_arm(&client, id, "/etc", Instant::now()), completion::CompGate::Arm, "control: completion arms");
    let wait = ctl_wait_prompt(&core, id);
    assert!(!unverified(&wait), "control: wait passes the verification gate: {wait:?}");
    let run = ctl_run(&core, id);
    assert!(!unverified(&run), "control: run passes the verification gate: {run:?}");
}

/// N7: a NEW typed session's shell is its own incarnation — hooked with a
/// token of its own, installed at its depth when the holder reports it
/// created (R8 reused the login shell's token while the new shell's counter
/// restarted at 0: their records were indistinguishable). Its own hook then
/// verifies it; the login shell's token is no longer accepted there.
#[test]
fn a_new_typed_shell_is_its_own_incarnation() {
    let core = test_core();
    let id = Uuid::new_v4();
    let sid = typed_held_attach(&core, id, true, true);
    let at = core.blocks.lock().get(&id).map(|s| s.tokens().1).unwrap_or_default();
    let file = persist::test_file(&core, id);
    assert_eq!(at.len(), 1, "premise: one shell at the typed depth");
    assert_ne!(at[0], "T1", "the login shell's token is gone from its depth");
    assert_eq!(at[0], file.typed_token, "the created shell's own token is there (and recorded)");
    assert_ne!(blocks::shell_id(&at[0]), blocks::shell_id("T1"), "its records are another incarnation's");
    assert!(core.blocks.lock().get_mut(&id).and_then(|s| s.classify_token("T1")).is_none(), "the login token is not accepted at that depth any more");
    persist::PersistFile::delete(sid);
}

/// K12: a NEW typed session (the old one was gone) is not verified by its
/// predecessor's record.
#[test]
fn a_new_typed_session_is_not_verified_by_its_predecessor() {
    let core = test_core();
    let id = Uuid::new_v4();
    let sid = typed_held_attach(&core, id, true, true);
    assert!(!persist::test_file(&core, id).hooks_verified, "a created typed session starts unverified");
    // M7: a sync and a certification AFTER the creation, before the new
    // shell's first hook, never carry the login shell's verification over.
    core.persist_sync_held(id);
    core.persist_certify(id);
    assert!(!persist::test_file(&core, id).hooks_verified, "M7: still unverified after a sync and a certification");
    let (front, local) = core.blocks.lock().get(&id).map(|s| (s.front_verified(), s.hooks_live)).unwrap();
    assert!(!front, "M7: the automation gates see the new shell unverified");
    assert!(local, "the tab's own shell stays verified");
    // Control: the new shell's OWN hook (its creation token) verifies it.
    let tok = persist::test_file(&core, id).typed_token;
    assert!(!tok.is_empty(), "premise: the creation token is recorded");
    core.on_block_event(id, 5, blocks::BlockEvent {
        token: tok,
        verb: blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() },
        offset_in_chunk: 0,
    });
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.front_verified()), "control: its own hook verifies it");
    core.persist_sync_held(id);
    assert!(persist::test_file(&core, id).hooks_verified, "control: and the checkpoint follows");
    persist::PersistFile::delete(sid);
}

/// A writer that records what reaches the PTY.
struct Capture(Arc<Mutex<Vec<u8>>>);
impl Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Terminal `id`'s PTY writer, replaced by a recorder.
pub(super) fn capture_writes(core: &Core, id: Uuid) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(Mutex::new(Box::new(Capture(buf.clone()))));
    }
    buf
}

/// K5: a pwsh tab with a hooked nested ssh shell (T1) whose injection is
/// holding what the user typed for it.
fn nested_injection_holding(core: &Core, id: Uuid) -> Arc<Mutex<Vec<u8>>> {
    add_typed_tab(core, id, "ssh u@h");
    add_session(core, id, 3);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.nested_life.lock().insert(id, NestedLife { opened: Instant::now(), established: true });
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    core.test_injection_holding(id, 1, b"rm -rf build\r");
    capture_writes(core, id)
}

/// K5: input held for a nested shell is NEVER flushed into the local shell
/// once the nested world retired — through both production retirement
/// callers, reached by the real outer prompt (ssh died: 255 → the
/// reinstate path; a clean logout: 0 → the clear path). Control: while the
/// shell it was typed for still stands, a stand-down delivers it.
#[test]
fn held_input_is_never_flushed_into_the_shell_left_behind() {
    for (exit, path) in [(255i64, "reinstate_nested_chain"), (0, "clear_nested_chain")] {
        let core = test_core();
        let id = Uuid::new_v4();
        let written = nested_injection_holding(&core, id);
        let outer_prompt = blocks::BlockEvent {
            token: "OUT".into(),
            verb: blocks::HookVerb::Pre { exit: Some(exit), n: 1, cwd: "C:\\".into(), native: None },
            offset_in_chunk: 0,
        };
        core.on_block_event(id, 10, outer_prompt);
        assert!(!core.nesthooks.lock().contains_key(&id), "premise ({path}): the retirement removed the injection");
        // Premise: the path taken is the one named (a death replays the
        // chain, a clean logout retires the breadcrumb).
        let replays = core.reestablish.lock().contains_key(&id);
        let chain = core.state.lock().terminal(id).is_some_and(|t| t.nested_chain.is_some());
        assert_eq!((replays, chain), if exit == 255 { (true, true) } else { (false, false) }, "premise: the {path} path ran");
        assert!(written.lock().is_empty(), "({path}) nothing typed for the nested shell reached the local one: {:?}", String::from_utf8_lossy(&written.lock()));
        assert_eq!(nesthook::TEST_HELD_DISCARDED.lock().get(&id).copied(), Some(13), "({path}) the held input was discarded");
    }
    // Control: the shell it was typed for still stands — a stand-down
    // delivers what the user typed.
    let core = test_core();
    let id = Uuid::new_v4();
    let written = nested_injection_holding(&core, id);
    core.cancel_nesthook(id, "test stand-down");
    // R12 (Astra 5): the parked reads get their neutral completion first.
    assert!(written.lock().ends_with(b"rm -rf build\r"), "control: delivered to the shell it was typed for");
}

/// M1: a SUCCESSFUL payload's held input is judged again after the
/// payload's (blocking) writes — the shell it was typed for retired, or was
/// REPLACED at the same depth, meanwhile: the payload is written (it guards
/// itself), the held bytes are not. Control: the shell still stands — they
/// follow the payload.
#[test]
fn held_input_after_a_payload_goes_only_to_its_own_shell() {
    for change in ["none", "retired", "replaced", "deeper", "closed"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let written = nested_injection_holding(&core, id);
        let (at, go) = testpoint::pause_for("payload-written", id);
        let c2 = core.clone();
        let sender = std::thread::spawn(move || c2.test_send_payload(id));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the payload was written");
        assert!(!written.lock().is_empty(), "premise ({change}): the payload lines reached the PTY");
        match change {
            "retired" => {
                core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
            }
            "replaced" => {
                if let Some(s) = core.blocks.lock().get_mut(&id) {
                    s.restore_tokens_all("OUT".into(), vec!["T2".into()], true);
                }
            }
            // N2: a DEEPER shell is in front now (registered since): the
            // shell the bytes were typed for still holds its slot, but it is
            // not the one reading.
            "deeper" => {
                core.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("T9".into()));
            }
            // N2: the nested world closed (the local prompt is back).
            "closed" => {
                core.nested_open.lock().remove(&id);
            }
            _ => {}
        }
        go.send(()).expect("go");
        join_within(sender, 10, "send");
        let out = String::from_utf8_lossy(&written.lock()).into_owned();
        assert_eq!(out.contains("rm -rf build"), change == "none", "{change}: the held input follows the payload only into its own shell");
    }
}

/// M1: input held while a session (re)attaches is released only to the
/// spawn it was held for, and only when that shell is established. A
/// timeout cannot establish it: discarded (R7 typed it into whatever was in
/// front). A session REPLACED between the writer's selection and the
/// release: discarded. Control: a confirmed release of the same spawn
/// delivers.
#[test]
fn input_held_while_attaching_goes_only_to_its_own_spawn() {
    for case in ["confirmed", "timeout", "replaced"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 4);
        persist::test_hold_connecting(&core, id, b"make deploy\r");
        let written = capture_writes(&core, id);
        let (at, go) = testpoint::pause_for("release-selected", id);
        let c2 = core.clone();
        let confirmed = case != "timeout";
        let epoch = persist::test_epoch(&core, id);
        let release = std::thread::spawn(move || c2.persist_release_input(id, epoch, "test", confirmed));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the release selected its writer");
        if case == "replaced" {
            add_session(&core, id, 5);
        }
        go.send(()).expect("go");
        join_within(release, 10, "release");
        let out = String::from_utf8_lossy(&written.lock()).into_owned();
        assert_eq!(out.contains("make deploy"), case == "confirmed", "{case}: delivered only to its own established spawn");
        if case != "confirmed" {
            assert_eq!(persist::TEST_RELEASE_DISCARDED.lock().as_ref().and_then(|m| m.get(&id).copied()), Some(12), "{case}: discarded, said");
        }
        persist::PersistFile::delete(id);
    }
}

/// N2: a chunk that OVERFLOWS the injection's hold is the same user's input
/// for the same shell: it follows the held bytes' verdict, judged after the
/// payload's writes. Shell retired meanwhile: neither the held bytes nor
/// the chunk reach the PTY (R8 wrote the chunk raw whatever the verdict).
/// Control: the shell still stands — payload, held bytes, then the chunk.
#[test]
fn an_overflowing_chunk_follows_the_held_verdict() {
    for retired in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let written = nested_injection_holding(&core, id);
        if retired {
            core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
        }
        let mut chunk = vec![b'x'; 70 * 1024];
        chunk.extend_from_slice(b"OVERFLOW-END");
        let _ = core.write_user_input(id, &chunk, "test");
        let out = String::from_utf8_lossy(&written.lock()).into_owned();
        assert!(out.contains(" #pb:"), "{retired}: premise: the payload was written (the hold overflowed)");
        assert_eq!(out.contains("OVERFLOW-END"), !retired, "{retired}: the overflowing chunk follows the verdict");
        assert_eq!(out.contains("rm -rf build"), !retired, "{retired}: so do the held bytes");
        if retired {
            assert_eq!(nesthook::TEST_OVERFLOW_DISCARDED.lock().get(&id).copied(), Some(chunk.len()), "discarded, said");
        }
    }
}

/// N2: the replay window's TIMEOUT proves nothing about what is in front:
/// the input typed meanwhile is discarded, never typed (R8 released it as
/// confirmed — into the local shell when the link had died). Driven through
/// the production timer (`pump_persist`).
#[test]
fn a_replay_timeout_never_types_held_input() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    persist::test_hold_replaying(&core, id, b"make deploy\r", Duration::from_secs(60));
    let written = capture_writes(&core, id);
    core.pump_persist();
    assert!(!String::from_utf8_lossy(&written.lock()).contains("make deploy"), "never typed");
    assert_eq!(persist::TEST_RELEASE_DISCARDED.lock().as_ref().and_then(|m| m.get(&id).copied()), Some(12), "discarded, said");
    assert!(!persist::test_holding(&core, id), "the window closed");
    persist::PersistFile::delete(id);
}

/// N2: a release decided for runtime A, while A was REPLACED by B (a
/// relaunch, a new typed episode — same session, same writer), touches
/// nothing of B: B's hold stays, its buffer is neither typed nor dropped
/// (R8 opened B's hold and took its buffer).
#[test]
fn a_release_never_touches_a_successor_runtime() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    persist::test_hold_connecting(&core, id, b"for-A\r");
    let a = persist::test_epoch(&core, id);
    let written = capture_writes(&core, id);
    let (at, go) = testpoint::pause_for("release-selected", id);
    let c2 = core.clone();
    let release = std::thread::spawn(move || c2.persist_release_input(id, a, "test", true));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's release selected its writer");
    persist::test_install_held(&core, id, 4);
    persist::test_hold_connecting(&core, id, b"for-B\r");
    assert_ne!(persist::test_epoch(&core, id), a, "premise: B replaced A");
    go.send(()).expect("go");
    join_within(release, 10, "release");
    assert!(written.lock().is_empty(), "nothing typed");
    assert!(persist::test_holding(&core, id), "B's hold stands");
    assert_eq!(persist::test_held(&core, id), b"for-B\r".to_vec(), "B's buffer untouched");
    persist::PersistFile::delete(id);
}

/// N2: a holder's auth request is answered only for the runtime that made
/// it, on its own spawn, with its shell in front — judged under the
/// writer. A successor installed while the answer waited for the writer:
/// NO secret is typed (R8 typed the successor's secret and marked it
/// answered). Control: the same request, nothing replaced — answered.
#[test]
fn an_auth_answer_only_ever_goes_to_its_own_runtime() {
    for replaced in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 4);
        let written = capture_writes(&core, id);
        let htok = persist::test_htok(&core, id);
        let (at, go) = testpoint::pause_for("auth-writer", id);
        let c2 = core.clone();
        let asker = std::thread::spawn(move || {
            c2.on_holder_event(id, 4, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
                token: htok,
                verb: blocks::HookVerb::Holder { verb: "hauth".into(), json: br#"{"ack":1}"#.to_vec() },
                offset_in_chunk: 0,
            });
        });
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the answer holds the writer");
        if replaced {
            persist::test_install_held(&core, id, 4);
        }
        go.send(()).expect("go");
        join_within(asker, 10, "auth");
        let typed = !written.lock().is_empty();
        assert_eq!(typed, !replaced, "replaced={replaced}: a secret typed only for its own runtime");
        assert_eq!(persist::test_auth_answered(&core, id), !replaced, "replaced={replaced}: the successor is never marked answered");
        persist::PersistFile::delete(id);
    }
}

/// N2: an in-band upload's held input is judged AGAIN after the
/// terminator's (blocking) write: the shell retired meanwhile — it is not
/// delivered (R8 judged once, before the terminator).
#[test]
fn an_upload_releases_held_input_only_to_a_shell_still_in_front() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    persist::test_hold_input(id, b"rm -rf build\r");
    let (at, go) = testpoint::pause_for("upload-terminator-written", id);
    let c2 = core.clone();
    let finisher = std::thread::spawn(move || persist::test_upload_verified(&c2, id, &tok));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the terminator was written");
    core.nested_open.lock().remove(&id);
    core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
    go.send(()).expect("go");
    join_within(finisher, 10, "finish");
    let last = persist::test_last_finish(id);
    assert_eq!(last.map(|l| (l.1, l.2)), Some((13, false)), "the held bytes were not delivered to a retired shell");
}

/// K5: a GUARDED episode's held input needs POSITIVE transport evidence:
/// with none (a WSL tab: no ssh.exe to watch) it is discarded even though
/// everything else about the episode checks out; with a live watched
/// process (control) it is delivered.
#[test]
fn held_input_of_a_guarded_episode_needs_transport_evidence() {
    for evidence in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_typed_tab(&core, id, "ssh u@h");
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        let key = persist::host_key("ssh", &["u@h".to_string()]);
        persist::consent_set(&key, true);
        let ssh = if evidence { vec![Arc::new(procinfo::ProcWatch::new(std::process::id()))] } else { Vec::new() };
        core.test_guarded_injection_holding(id, 3, "ssh u@h", &key, ssh, b"ls\r");
        let written = capture_writes(&core, id);
        core.cancel_nesthook(id, "test stand-down");
        let got = String::from_utf8_lossy(&written.lock()).into_owned();
        // (R12, Astra 5: the parked reads get a neutral completion either way.)
        assert_eq!(got.contains("ls\r"), evidence, "evidence {evidence}: delivered exactly with positive transport evidence ({got:?})");
    }
}

/// K5: an executable payload runs only in the shell carrying its episode's
/// token — its body is wrapped in that check (the local shell left behind
/// a dead link never runs it, whatever the process evidence said).
#[test]
fn an_executable_payload_runs_only_in_its_own_shell() {
    let inj = bootstrap::nested_payload_for("0123456789abcdef", "echo PAYLOAD").expect("payload");
    let body = String::from_utf8(crate::daemon::bootstrap::test_b64_decode(&inj.bash_b64)).expect("utf8");
    let guard = body.find("if [ \"${__TC_TOK-}\" = '0123456789abcdef' ]; then").expect("the token check");
    assert!(guard < body.find("echo PAYLOAD").expect("body"), "the body runs inside the check: {body}");
    assert!(bootstrap::nested_payload_for("bad'token", "x").is_none(), "an unsafe token yields no payload");
}

/// G3: a certification's snapshot of the held shells, taken before its
/// unlocked fsync, never overwrites a NEWER identity written meanwhile. The
/// competing write (a nested shell registering) is injected exactly at the
/// contested point — between the snapshot and the commit — and the
/// premise (the commit really wrote a checkpoint) is asserted.
#[test]
fn a_certification_never_overwrites_a_newer_held_identity() {
    let core = test_core();
    let id = Uuid::new_v4();
    let j = add_journal(&core, id);
    persist::test_install_held(&core, id, 3);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec![], false);
    let len = j.lock().absolute_len();
    persist::test_set_mark(&core, id, 5, len);
    let c2 = core.clone();
    *persist::TEST_AFTER_SNAPSHOT.lock() = Some(Box::new(move || {
        c2.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("ROOT".into()));
        c2.persist_sync_held(id);
    }));
    let _ = j.lock().append(b"more\r\n");
    core.persist_certify(id);
    let f = persist::PersistFile::load(id);
    assert_eq!(f.mark, Some(5), "premise: the certification committed a checkpoint");
    assert_eq!(f.nested_tokens, vec!["ROOT".to_string()], "the newer held identity survives the certification");
    persist::PersistFile::delete(id);
}


/// K3: an identity acknowledgement means ON DISK. A sync whose write fails
/// is not acknowledged — and the NEXT sync writes it, although memory
/// already matches (the R6 short-circuit returned true forever).
#[test]
fn a_failed_identity_write_is_retried_by_the_next_sync() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec!["ROOT".into()], true);
    let path = persist::test_checkpoint_path(id);
    privfile::test_fail_writes(&path, true);
    assert!(!core.persist_sync_held(id), "a failed write is not acknowledged");
    privfile::test_fail_writes(&path, false);
    assert_eq!(persist::test_file(&core, id).nested_tokens, vec!["ROOT".to_string()], "premise: memory already matches");
    assert!(!path.exists(), "premise: nothing on disk");
    assert!(core.persist_sync_held(id), "the retry is acknowledged");
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "…because it reached the disk");
    persist::PersistFile::delete(id);
}

/// K4: a CERTIFICATION is a competing identity writer like any other. A
/// sync's snapshot (LOGIN only) is held at its contested point; a nested
/// shell (ROOT) registers and a certification commits it; the stale
/// snapshot never commits over it — in memory or on disk.
#[test]
fn a_stale_identity_snapshot_never_overwrites_a_certified_one() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    let j = add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec![], true);
    let (at, go) = testpoint::pause_for("sync-snapshot", id);
    let c2 = core.clone();
    let stale = std::thread::spawn(move || c2.persist_sync_held(id));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the sync took its (LOGIN-only) snapshot");
    // ROOT registers; a certification (not a sync) commits it.
    core.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("ROOT".into()));
    let len = j.lock().absolute_len();
    persist::test_set_mark(&core, id, 5, len);
    let _ = j.lock().append(b"more\r\n");
    core.persist_certify(id);
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "premise: the certification wrote ROOT");
    go.send(()).expect("release");
    join_within(stale, 10, "the stale sync");
    assert_eq!(persist::test_file(&core, id).nested_tokens, vec!["ROOT".to_string()], "the stale snapshot never committed over ROOT");
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "nor on disk");
    persist::PersistFile::delete(id);
}

/// K4: a snapshot is bound to the RUNTIME it was read from, not only its
/// generation (every runtime starts at 0). Read from runtime A, A is
/// replaced by B (generation 0 too) whose shells carry NEW: the snapshot
/// never commits into B — the sync re-reads B's own shells.
#[test]
fn a_snapshot_of_a_replaced_runtime_never_commits_into_its_successor() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OLD".into(), vec![], true);
    let (at, go) = testpoint::pause_for("sync-snapshot", id);
    let c2 = core.clone();
    let stale = std::thread::spawn(move || c2.persist_sync_held(id));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the sync read runtime A's shells (OLD)");
    // A is replaced by B; B's shells carry NEW; B's generation is A's.
    let gen_a = persist::test_shells_gen(&core, id);
    persist::test_install_held(&core, id, 5);
    assert_eq!(persist::test_shells_gen(&core, id), gen_a, "premise: the successor's generation equals the stale one");
    if let Some(s) = core.blocks.lock().get_mut(&id) {
        s.restore_tokens_all("NEW".into(), vec![], true);
    }
    go.send(()).expect("release");
    join_within(stale, 10, "the stale sync");
    assert_eq!(persist::test_file(&core, id).outer_token, "NEW", "the successor records its own shells, never the predecessor's snapshot");
    persist::PersistFile::delete(id);
}

/// M3: a retirement capture of runtime A — its version read, then held at
/// its contested point — never freezes runtime B that replaced A meanwhile
/// (R7 took the epoch mismatch for "a newer identity": B's identity froze,
/// and every later sync of B was refused). Control: a capture of the
/// current runtime freezes it.
#[test]
fn a_stale_capture_never_freezes_the_replacement_runtime() {
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 4);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
        let read_gen = core.persist_shells_gen(id);
        let (at, go) = testpoint::pause_for("capture", id);
        let c2 = core.clone();
        let capture = std::thread::spawn(move || c2.persist_capture_held(id, ("OUT".into(), vec![]), vec![], read_gen, false));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's capture is at its contested point");
        if replaced {
            persist::test_install_held(&core, id, 5);
            assert!(core.persist_shells_gen(id).is_some_and(|v| Some(v) != read_gen), "premise: B replaced A");
        }
        go.send(()).expect("go");
        join_within(capture, 10, "capture");
        assert_eq!(persist::test_frozen(&core, id), !replaced, "replaced {replaced}: frozen exactly when the capture is of the current runtime");
        persist::PersistFile::delete(id);
    }
}

/// G3: when a nested shell retires (its outer prompt returns — depth
/// shrinks), the checkpoint stops naming it at once, mark or no mark: a
/// power cut a moment later must not restore a dead subtree. Through the
/// real hook path (a token-checked outer `pre`).
#[test]
fn a_retiring_nested_shell_leaves_the_checkpoint() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec!["ROOT".into()], false);
    core.nested_open.lock().insert(id);
    core.persist_sync_held(id);
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "premise: the nested shell is checkpointed");
    let outer_prompt = blocks::BlockEvent {
        token: "OUTER".into(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/home/u".into(), native: None },
        offset_in_chunk: 0,
    };
    core.on_block_event(id, 10, outer_prompt);
    let (_, nested) = core.blocks.lock().get(&id).map(|s| s.tokens()).expect("store");
    assert!(nested.is_empty(), "premise: the outer prompt retired the nested shell");
    assert!(persist::PersistFile::load(id).nested_tokens.is_empty(), "the checkpoint no longer names the dead nested shell");
    persist::PersistFile::delete(id);
}


/// G5: held input is released only under the SAME complete verdict as
/// every stream write — an upload whose transport died (its ssh.exe gone)
/// never flushes what the user typed for the remote shell into whatever
/// shell is in front now.
#[test]
fn held_input_is_never_released_into_another_shell() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let _tok = persist::test_start_upload(id, 7, "T1");
    persist::test_upload_to_arch(id);
    persist::test_hold_input(id, b"secret-cmd\r");
    let me = std::process::id();
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.root_pid = Some(me);
    }
    persist::test_set_upload_dead(id);
    core.inband_injection_stopped(id);
    let last = persist::test_last_finish(id);
    assert_eq!(last.map(|l| l.1), Some(11), "premise: the upload ended holding the typed bytes");
    assert_ne!(last.map(|l| l.0), Some(persist::UpOwner::Owns), "a dead transport never owns the release of held input");
}

/// G5: a late payload re-checks its episode under the writer right before
/// it is typed; lost, nothing is typed and its held input is discarded.
#[test]
fn a_late_payload_is_never_typed_once_its_episode_is_gone() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    persist::test_begin_kill_phase(id, 7);
    // The guard names spawn 6: the terminal restarted (spawn 7 in front).
    let (written, left) = core.test_payload_write(id, 6, b"typed\r");
    assert!(!written && !left, "nothing typed, the injection and its held input gone");
    assert_eq!(persist::test_kill_phase_state(id), (false, false), "its kill phase and promotion released");
}


/// G13: the stream LOOP never runs more than INBAND_WINDOW lines ahead of
/// what the host acknowledged — and acknowledgements count only lines
/// actually sent (a flood of acks cannot open the window past them). The
/// loop's blocking points are observed through its own report (no sleeps
/// stand in for them).
#[test]
fn the_stream_loop_is_bounded_by_acknowledged_sent_lines() {
    use persist::{INBAND_ACK_EVERY, INBAND_WINDOW};
    let core = test_core();
    let id = Uuid::new_v4();
    let writer = add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    let (tx, rx) = std::sync::mpsc::channel();
    persist::TEST_WINDOW_WAIT.lock().get_or_insert_with(HashMap::new).insert(id, tx);
    let lines: Vec<String> = (0..100).map(|_| "#A\r".to_string()).collect();
    let c2 = core.clone();
    let t2 = tok.clone();
    let job = std::thread::spawn(move || c2.inband_stream_lines(id, 7, &t2, &lines));
    let _ = rx.recv_timeout(Duration::from_secs(10)).expect("the loop blocks on the window");
    assert_eq!(persist::test_upload_sent(id, None), Some(INBAND_WINDOW), "nothing past the window is written without acknowledgement");
    // A flood of acknowledgements (far more than was sent).
    let ack = blocks::BlockEvent {
        token: tok.clone(),
        verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: br#"{"kind":"ack","text":""}"#.to_vec() },
        offset_in_chunk: 0,
    };
    // The flood lands while the loop cannot write (the writer is held):
    // whatever the window allows, nothing more is SENT meanwhile.
    let w = writer.lock();
    for _ in 0..12 {
        core.on_holder_event(id, 7, persist::HolderAt { abs: 0, alt: false }, &ack);
    }
    assert_eq!(persist::test_upload_acked(id), Some(INBAND_WINDOW), "acks count only lines actually sent");
    drop(w);
    let _ = rx.recv_timeout(Duration::from_secs(10)).expect("the loop blocks again");
    assert_eq!(persist::test_upload_sent(id, None), Some(2 * INBAND_WINDOW), "the window opened by exactly what was acknowledged");
    let _ = INBAND_ACK_EVERY;
    persist::test_end_upload(id);
    assert!(!job.join().expect("job"), "an ended upload stops the loop");
    persist::TEST_WINDOW_WAIT.lock().get_or_insert_with(HashMap::new).remove(&id);
}


/// G4: competing production reporters of ONE exit (the reader's panic
/// path and the waiter) finalize it exactly once — the later one never
/// takes "no session any more" for "drained" and never starts the
/// automatic reconnect of a held session whose end was not seen.
#[test]
fn one_exit_is_finalized_once_whoever_reports_it() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    let drain = session::exit_drain(id).expect("session");
    session::drain_fail(&drain); // premise: the reader died
    persist::test_install_held(&core, id, 3);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).hooks_live = true;
    let gate = Arc::new(std::sync::Barrier::new(2));
    let mut jobs = Vec::new();
    for code in [None, Some(255)] {
        let (c2, g2) = (core.clone(), gate.clone());
        jobs.push(std::thread::spawn(move || {
            g2.wait();
            c2.on_exit(id, 3, code);
        }));
    }
    for j in jobs {
        j.join().expect("reporter");
    }
    assert!(!core.reconnects.lock().contains_key(&id), "no reporter may turn the unconfirmed end into a reconnect");
    assert!(session::claim_exit(id, 3).is_none(), "finalized: nothing left to claim");
    let st = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).unwrap_or_default();
    assert!(st.retry, "the one finalizer offered Retry");
}


/// A Custom terminal running `cmd.exe /d /c exit 7` (it exits at once).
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

/// J8: through the production spawn path (`launch` → `session::spawn`),
/// publication held at its last step: the child exits (the waiter
/// reports) BEFORE the session is published — the exit is NOT finalized
/// early (nothing claims it), and once launch publishes, it is finalized:
/// the terminal ends Dead, never a ghost Running tab. Second leg: the
/// READER panics before publication — the same.
#[test]
fn an_exit_reported_before_publication_is_finalized_at_publication() {
    for reader_panics in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        quick_exit_terminal(&core, id);
        if reader_panics {
            session::TEST_READER_PANIC.lock().get_or_insert_with(Default::default).insert(id);
        }
        let (at, go) = testpoint::pause_for("publish", id);
        let deferred = testpoint::arm_for("exit-deferred", id);
        let c2 = core.clone();
        let launcher = std::thread::spawn(move || c2.launch(id));
        at.recv_timeout(Duration::from_secs(20)).expect("premise: launch reached its publication");
        // The early report lands while publication is pending: the waiter
        // (the child exits at once) — or the reader's panic path. An event,
        // not a sleep.
        deferred
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("premise: an exit was reported before the spawn was published (reader_panics={reader_panics})"));
        assert!(session::exit_drain(id).is_some(), "nothing finalized the exit before publication (reader_panics={reader_panics})");
        let finalized = testpoint::arm_for("exit-finalized", id);
        go.send(()).expect("publish");
        launcher.join().expect("launch");
        finalized.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("finalized at publication (reader_panics={reader_panics})"));
        assert!(session::exit_drain(id).is_none(), "finalized once (reader_panics={reader_panics})");
        // K7: never on the launching thread (it may be a GUI connection's).
        let on = Core::test_finalized_on(id).unwrap_or_default();
        assert!(on.starts_with("exit-final-"), "finalized off the launching thread (on {on:?}, reader_panics={reader_panics})");
        assert_ne!(status_of(&core, id), Some(TermStatus::Running), "never a ghost Running tab (reader_panics={reader_panics})");
        assert!(!core.sessions.lock().contains_key(&id), "the dead session is not left in the map (reader_panics={reader_panics})");
    }
}

/// K13: two resizes of one terminal race — the OLDER one is held between
/// recording its size and applying it while the NEWER one records and
/// applies; the older one, applied last, must apply the NEWEST size (R6:
/// its own stale one won). Then the same against launch's catch-up: held
/// after it looked up the session, a resize lands; the catch-up applies the
/// newest size, never the one state held when it began.
#[test]
fn the_newest_size_wins_whichever_resize_applies_last() {
    use alacritty_terminal::grid::Dimensions;
    let size = |core: &Core, id: Uuid| core.sessions.lock().get(&id).map(|s| { let t = s.term.lock(); (t.columns(), t.screen_lines()) });
    // Two resizes.
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    let (at, go) = testpoint::pause_for("resize-apply", id);
    let c2 = core.clone();
    let older = std::thread::spawn(move || c2.do_resize(id, 100, 30));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the older resize recorded 100x30 and is held before applying");
    core.do_resize(id, 120, 40);
    assert_eq!(size(&core, id), Some((120, 40)), "premise: the newer resize applied 120x40");
    go.send(()).expect("go");
    join_within(older, 10, "the older resize");
    assert_eq!(size(&core, id), Some((120, 40)), "the newest size wins although the older resize applied last");
    // Launch's catch-up against a resize.
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    core.do_resize(id, 100, 30);
    let (at, go) = testpoint::pause_for("catch-up-read", id);
    let c2 = core.clone();
    let catch_up = std::thread::spawn(move || c2.apply_state_size(id, (80, 24)));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the catch-up began (state then held 100x30)");
    core.do_resize(id, 130, 45);
    go.send(()).expect("go");
    join_within(catch_up, 10, "the catch-up");
    assert_eq!(size(&core, id), Some((130, 45)), "the catch-up never applies a size older than the newest");
}

/// r3-10 (the PTY-resize repaint bug): every PTY resize writes the geometry
/// change into the terminal's stream (journal + fanout) — the size before
/// and the size after, as XTWINOPS reports — because ConPTY's own resize
/// repaint carries none and every journal re-parse follows the stream's
/// reports. Both resize paths stamp (the resize and launch's catch-up); a
/// no-op resize stamps nothing.
#[test]
fn a_pty_resize_stamps_its_geometry_into_the_stream() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    let tail = |core: &Core| core.journal(id).expect("journal").lock().tail();
    core.do_resize(id, 100, 30);
    let one = serialize::geometry_stamp((80, 24), (100, 30));
    assert_eq!(tail(&core), one, "the resize is on record, old size then new");
    core.do_resize(id, 100, 30);
    assert_eq!(tail(&core), one, "an unchanged size writes nothing");
    // Launch's catch-up resize (a Resize that landed while spawning).
    core.size_want.lock().insert(id, (120, 40));
    core.apply_state_size(id, (80, 24));
    let mut two = one.clone();
    two.extend(serialize::geometry_stamp((100, 30), (120, 40)));
    assert_eq!(tail(&core), two, "the catch-up stamps too");
}

/// r3-10 (Neon 10 #2): the mirror takes the new size BEFORE the ConPTY
/// call — conhost's repaint at the new size can be ingested the moment
/// ResizePseudoConsole lands, and parsed into a mirror still at the old
/// size a taller repaint scrolled real rows into its history. Held at the
/// ConPTY call, the mirror is already resized, and no term lock is held.
#[test]
fn the_mirror_is_resized_before_the_pty() {
    use alacritty_terminal::grid::Dimensions;
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("session");
    let (at, go) = testpoint::pause_for("pty-resize", id);
    let c2 = core.clone();
    let resize = std::thread::spawn(move || c2.do_resize(id, 100, 30));
    at.recv_timeout(Duration::from_secs(10)).expect("the resize reached its ConPTY call");
    let size = term.try_lock_unfair().map(|t| (t.columns(), t.screen_lines()));
    assert_eq!(size, Some((100, 30)), "the mirror is at the new size (and unlocked) before the PTY resizes");
    go.send(()).expect("go");
    join_within(resize, 10, "the resize");
}

/// M2: a reconnect attempt whose process was SPAWNED is `on_exit`'s to
/// judge — the caller never re-arms the ladder from "the terminal is Dead".
/// Forced order: the attempt's exit is finalized (and its ladder stopped —
/// what an auth wall does) BEFORE the launch returns; the ladder stays
/// stopped (R7 inferred a synchronous failure from Dead and re-armed it).
/// The attempt's ssh prints a REAL rejection and exits 255 (N4: no
/// shortcut through the map — `on_exit` itself must stop the ladder).
fn rejected_attempt_terminal(core: &Core, id: Uuid) {
    quick_exit_terminal(core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.args = vec!["/d".into(), "/c".into(), "echo Permission denied (publickey).& exit 255".into()];
    }
}

#[test]
fn a_spawned_attempt_never_re_arms_a_stopped_ladder() {
    let core = test_core();
    let id = Uuid::new_v4();
    rejected_attempt_terminal(&core, id);
    let rung = reconnect::test_watch(&core, id);
    let exited = testpoint::arm_for("on-exit-done", id);
    let (returning, go) = testpoint::pause_for("launch-return", id);
    let done = testpoint::arm_for("probe-launch-done", id);
    core.probe_aware_launch(id, Some(rung));
    returning.recv_timeout(Duration::from_secs(20)).expect("premise: the launch is about to return");
    exited.recv_timeout(Duration::from_secs(20)).expect("premise: the exit was finalized before the launch returned");
    assert!(!core.reconnects.lock().contains_key(&id), "premise: on_exit stopped the ladder on the real rejection");
    go.send(()).expect("go");
    done.recv_timeout(Duration::from_secs(20)).expect("the probe-aware launch finished");
    assert!(!core.reconnects.lock().contains_key(&id), "a stopped ladder stays stopped");
}

/// M2: an attempt whose spawn FAILED synchronously is advanced — only while
/// the ladder is still at that attempt.
#[test]
fn a_failed_attempt_advances_only_its_own_ladder() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.program = "C:\\no\\such\\program-pulse-test.exe".into();
    }
    let rung = reconnect::test_watch(&core, id);
    // (Released: the worker also gave up its `probing` claim — the next
    // attempt below must not coalesce into this one.)
    let done = testpoint::arm_for("probe-launch-released", id);
    core.probe_aware_launch(id, Some(rung));
    done.recv_timeout(Duration::from_secs(20)).expect("finished");
    assert!(reconnect::test_waiting(&core, id), "a synchronous failure advances the ladder to its next rung");
    // Not current any more (the user cancelled): never resurrected.
    assert!(core.cancel_reconnect(id), "premise: a supervision was cancelled");
    let done = testpoint::arm_for("probe-launch-done", id);
    core.probe_aware_launch(id, Some(rung));
    done.recv_timeout(Duration::from_secs(20)).expect("finished");
    assert!(!core.reconnects.lock().contains_key(&id), "a failure of an attempt that is no longer current advances nothing");
}

/// N4: a rejection line still in the ingest queue when the exit is
/// reported is SEEN: the exit's tail is read after the drain. Forced order:
/// the ingest is held at the chunk carrying the rejection until `on_exit`
/// has reached its drain (R8 read the tail before it — the ladder retried a
/// rejected login).
#[test]
fn a_rejection_still_in_the_ingest_queue_stops_the_ladder() {
    let core = test_core();
    let id = Uuid::new_v4();
    rejected_attempt_terminal(&core, id);
    let rung = reconnect::test_watch(&core, id);
    let (queued, release) = testpoint::pause_for("ingest-rejection", id);
    let draining = testpoint::arm_for("exit-before-drain", id);
    let exited = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    // R10: launched AS that rung (only its own spawn's exit judges it).
    let launcher = std::thread::spawn(move || c2.launch_with(id, Some(rung), true));
    queued.recv_timeout(Duration::from_secs(20)).expect("premise: the rejection is in the ingest, unparsed");
    draining.recv_timeout(Duration::from_secs(20)).expect("premise: on_exit reached its drain with the rejection unparsed");
    release.send(()).expect("release");
    exited.recv_timeout(Duration::from_secs(20)).expect("the exit was finalized");
    join_within(launcher, 20, "launch");
    assert!(!core.reconnects.lock().contains_key(&id), "the ladder stopped on the rejection the drain delivered");
}

/// N4: the pump's transition applies only to the entry it SELECTED. A
/// Cancel between selection and transition is never resurrected (no
/// attempt fires); a NEW supervision started in that window is left as it
/// is (not fired early, not overwritten).
#[test]
fn a_cancel_between_selection_and_transition_stays_cancelled() {
    for successor in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        if let Some(t) = core.state.lock().terminal_mut(id) {
            t.status = TermStatus::Dead;
            // (An attempt, should one fire, fails at once: no network.)
            t.program = r"C:\no-such-dir-pulse-test\ssh.exe".into();
        }
        reconnect::test_wait_due(&core, id);
        let (selected, go) = testpoint::pause_for("reconnect-selected", id);
        let c2 = core.clone();
        let pump = std::thread::spawn(move || c2.pump_reconnects());
        selected.recv_timeout(Duration::from_secs(10)).expect("premise: the pump selected the due rung");
        assert!(core.cancel_reconnect(id), "premise: cancelled in between");
        if successor {
            assert!(core.manual_reconnect(id).is_ok(), "premise: a new supervision at the same rung");
        }
        go.send(()).expect("go");
        join_within(pump, 10, "pump");
        assert!(core.sessions.lock().get(&id).is_none(), "{successor}: no attempt was launched");
        let after = reconnect::test_rung(&core, id);
        assert_eq!(after, successor.then_some((0, false)), "{successor}: the cancel stands; a successor stays at its first rung, waiting");
    }
}

/// N4: a synchronous spawn failure advances its ladder only if, at the
/// moment of the transition, it is still the SAME supervision at that
/// rung — compared and written in one hold (R8 checked, released the map,
/// then inserted unconditionally: a Cancel in between was resurrected).
#[test]
fn a_cancel_before_a_failed_attempt_advances_is_never_resurrected() {
    let core = test_core();
    let id = Uuid::new_v4();
    let rung = reconnect::test_watch(&core, id);
    let (at, go) = testpoint::pause_for("reconnect-transition", id);
    let c2 = core.clone();
    let t = std::thread::spawn(move || c2.advance_reconnect_current(id, rung));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the transition is about to run");
    assert!(core.cancel_reconnect(id), "premise: cancelled in between");
    go.send(()).expect("go");
    assert!(!join_within(t, 10, "advance"), "not advanced");
    assert!(!core.reconnects.lock().contains_key(&id), "the cancelled ladder stays cancelled");
}

/// N5: an exit is RETIRED before any successor spawn of the terminal
/// begins. Forced order: A's exit is held right after the terminal was
/// published Dead (before its retirement reads anything by id), and B's
/// launch is started then — B begins only after A's retirement has ended.
/// (R8: B could attach in that window, and A's retirement froze B's
/// identity and cleaned B up by id.)
#[test]
fn a_successor_never_begins_inside_an_exits_retirement() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    let (dead, go) = testpoint::pause_for("exit-dead-published", id);
    let a = core.clone();
    assert_eq!(join_within(std::thread::spawn(move || a.launch(id)), 20, "launch A"), LaunchOutcome::Spawned);
    dead.recv_timeout(Duration::from_secs(20)).expect("premise: A's exit published the terminal Dead");
    assert_eq!(status_of(&core, id), Some(TermStatus::Dead), "premise: launchable again");
    let waiting = testpoint::arm_for("launch-awaits-retirement", id);
    let exited = testpoint::arm_for("on-exit-done", id);
    let b = core.clone();
    let launcher = std::thread::spawn(move || b.launch(id));
    waiting.recv_timeout(Duration::from_secs(20)).expect("premise: B's launch started");
    go.send(()).expect("release A");
    exited.recv_timeout(Duration::from_secs(20)).expect("A's retirement ended");
    join_within(launcher, 20, "launch B");
    let trace = testpoint::trace_for(id);
    let last = |p: &str| trace.iter().rposition(|t| *t == p).unwrap_or_else(|| panic!("{p} never hit: {trace:?}"));
    assert!(
        last("on-exit-done") < last("launch-past-retirement"),
        "B began only after A's retirement ended: {trace:?}"
    );
}

/// M2: an attached GUI stays attached across a launch whose child exited
/// before publication (the deferred-exit path): it is re-synced (Reset) and
/// the snapshot is broadcast (R7 returned early and left it detached).
#[test]
fn an_early_exit_never_detaches_an_attached_gui() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    let (tx, rx) = sync_channel::<Arc<[u8]>>(256);
    let client = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::from([id])), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto: crate::protocol::PROTO });
    core.clients.lock().push(client.clone());
    // N3: a LEGACY client too (proto < 12: pushed a Replay, re-attached).
    let (ltx, lrx) = sync_channel::<Arc<[u8]>>(256);
    let legacy = Arc::new(ClientConn { tx: ltx, attached: Mutex::new(HashSet::from([id])), alive: AtomicBool::new(true), sock: None, token: None, scope: SCOPE_FULL, self_session: None, proto: 11 });
    core.clients.lock().push(legacy.clone());
    let (at, go) = testpoint::pause_for("publish", id);
    let deferred = testpoint::arm_for("exit-deferred", id);
    // N3: the finalizer WINS — the resync is held until `on_exit` has run
    // (and removed the session).
    let (resync_at, resync_go) = testpoint::pause_for("exit-resync", id);
    let finalized = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || c2.launch(id));
    at.recv_timeout(Duration::from_secs(20)).expect("premise: launch reached its publication");
    deferred.recv_timeout(Duration::from_secs(20)).expect("premise: the exit was reported before publication");
    go.send(()).expect("go");
    resync_at.recv_timeout(Duration::from_secs(20)).expect("premise: the exit was published, the resync not yet run");
    finalized.recv_timeout(Duration::from_secs(20)).expect("premise: on_exit ran first");
    assert!(!core.sessions.lock().contains_key(&id), "premise: the session was removed before the resync");
    resync_go.send(()).expect("go");
    assert_eq!(join_within(launcher, 20, "launch"), LaunchOutcome::Spawned);
    let mut got_reset = false;
    while let Ok(f) = rx.try_recv() {
        if let Ok(D2C::Reset { id: rid, .. }) = crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) {
            got_reset |= rid == id;
        }
    }
    assert!(got_reset, "the attached GUI was re-synced (Reset) although the child exited early");
    let mut got_replay = false;
    while let Ok(f) = lrx.try_recv() {
        if let Ok(D2C::Replay { id: rid, .. }) = crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) {
            got_replay |= rid == id;
        }
    }
    assert!(got_replay && legacy.attached.lock().contains(&id), "the legacy GUI was replayed and re-attached");
}

/// M2: a spawn that fails part-way CLAIMS its exit before its gates
/// resolve: a started worker reporting in between (simulated at that exact
/// point) finalizes nothing for a spawn that never existed.
#[test]
fn a_failed_spawn_claims_its_exit_before_releasing_its_workers() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.args = vec!["/d".into(), "/k".into()];
    }
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    session::TEST_FAIL_WORKER.lock().get_or_insert_with(Default::default).insert(id, "pty-wait");
    let (between, go) = testpoint::pause_for("spawn-guard-between", id);
    let finalized = testpoint::arm_for("on-exit-done", id);
    let c2 = core.clone();
    let held = bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 };
    let spawner = std::thread::spawn(move || session::spawn(c2, &meta, 80, 24, serialize::Preface::default(), None, Some(&held)).is_err());
    between.recv_timeout(Duration::from_secs(20)).expect("premise: the failed spawn is giving up");
    let gen = session::TEST_GUARD_GEN.lock().as_ref().and_then(|m| m.get(&id).copied()).expect("its generation");
    // A started worker reports its exit right now.
    core.on_exit(id, gen, None);
    assert!(finalized.recv_timeout(Duration::from_millis(0)).is_err(), "a never-published spawn's exit is never finalized");
    go.send(()).expect("go");
    assert!(join_within(spawner, 20, "spawn"), "premise: the spawn failed");
}

/// K7: a spawn is published LAST — after its size, its staging and (held)
/// its ingest's release. At the very point of publication the exit gate is
/// still pending (an exit reported until then is recorded, not finalized
/// against a half-launched session); afterwards it is published.
#[test]
fn a_spawn_is_published_only_after_launch_has_finished_with_it() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.args = vec!["/d".into(), "/k".into()];
    }
    let (at, go) = testpoint::pause_for("exit-publish", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || c2.launch(id));
    at.recv_timeout(Duration::from_secs(20)).expect("premise: launch reached the end of its staging");
    let gate = core.sessions.lock().get(&id).map(|s| s.exit_gate.clone()).expect("premise: the session is in the map");
    assert_eq!(session::gate_state(&gate), session::Publication::Pending, "nothing is published before launch has finished with the session");
    go.send(()).expect("go");
    join_within(launcher, 20, "launch");
    assert_eq!(session::gate_state(&gate), session::Publication::Published, "then it is");
    let left = core.sessions.lock().remove(&id);
    if let Some(mut s) = left {
        let _ = s.killer.kill();
    }
}

/// K7: a HELD spawn whose terminal is deleted while it spawns, its child
/// already exited (the exit deferred): launch's guard resolves EVERY gate
/// before anything is finalized — the held ingest is released (it drains,
/// deciding nothing) — R12: claims the exit of the spawn it gave up (never
/// finalized, like any spawn never published: no `on_exit` on any thread),
/// and the held runtime the launch installed leaves with it (R6: a 10 s
/// self-stall on the drain, the ingest acting on a cancelled spawn, a
/// leaked runtime).
#[test]
fn a_held_spawn_deleted_mid_spawn_releases_everything() {
    let core = test_core();
    let id = Uuid::new_v4();
    quick_exit_terminal(&core, id);
    TEST_FAKE_HELD.lock().insert(id);
    // The exit reported before publication: the reader's panic path (a
    // held child cannot run before its ingest answers the console's
    // startup query — the ingest waits for publication).
    session::TEST_READER_PANIC.lock().get_or_insert_with(Default::default).insert(id);
    let (at, go) = testpoint::pause_for("launch-spawned", id);
    let deferred = testpoint::arm_for("exit-deferred", id);
    let ingest_released = testpoint::arm_for("ingest-cancelled", id);
    let finalized = testpoint::arm_for("exit-finalized", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || c2.launch(id));
    at.recv_timeout(Duration::from_secs(20)).expect("premise: the held spawn exists, not yet published");
    assert!(core.persist.lock().contains_key(&id), "premise: launch installed the held runtime");
    deferred.recv_timeout(Duration::from_secs(20)).expect("premise: the child's exit was reported (deferred)");
    // Deleted while it spawned.
    core.state.lock().terminals.retain(|t| t.id != id);
    go.send(()).expect("go");
    join_within(launcher, 20, "launch");
    ingest_released.recv_timeout(Duration::from_secs(20)).expect("the held ingest was released and drained, deciding nothing");
    // R12 (CD-1): a spawn given up before publication is never FINALIZED
    // (exactly `SpawnGuard`'s rule): launch claims its exit before its gates
    // resolve, so the deferred report runs no `on_exit` at all — on no
    // thread, the launching one included.
    assert!(testpoint::trace_for(id).contains(&"launch-gave-up"), "premise: launch gave the spawn up");
    assert!(finalized.try_recv().is_err(), "nothing finalizes a spawn that was never published");
    assert!(!testpoint::trace_for(id).contains(&"exit-claimed"), "no on_exit claimed it");
    assert!(!core.persist.lock().contains_key(&id), "the held runtime left with the deleted spawn");
    assert!(session::exit_drain(id).is_none(), "the exit's registration was withdrawn (claimed by the give-up)");
    TEST_FAKE_HELD.lock().remove(&id);
}

/// K7: a spawn that FAILS part-way — at each worker-start boundary — owns
/// what it started: its child is stopped, every gate resolved (a started
/// held ingest is released and drains), its exit registration withdrawn.
#[test]
fn a_spawn_failing_at_any_worker_start_releases_what_it_started() {
    for which in ["pty-read", "pty-ingest", "pty-wait"] {
        let core = test_core();
        let id = Uuid::new_v4();
        quick_exit_terminal(&core, id);
        if let Some(t) = core.state.lock().terminal_mut(id) {
            // Long-lived: only the failure path may end it.
            t.args = vec!["/d".into(), "/k".into()];
        }
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        session::TEST_FAIL_WORKER.lock().get_or_insert_with(Default::default).insert(id, which);
        let ingest_released = testpoint::arm_for("ingest-cancelled", id);
        let held = bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 };
        let r = session::spawn(core.clone(), &meta, 80, 24, serialize::Preface::default(), None, Some(&held));
        assert!(r.is_err(), "premise: the spawn failed at {which}");
        assert!(session::exit_drain(id).is_none(), "{which}: its exit registration was withdrawn");
        if which == "pty-wait" {
            // The ingest had started (and waited on publication): released.
            ingest_released.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{which}: the started ingest was released"));
        }
    }
}

/// J9: a reattach whose journal splice FAILS part-way (the kept bytes
/// copied, the new journal half-written) keeps everything consistent with
/// the journal it really has — the journal exactly as received (its bytes,
/// what a later replay serves), the command records and their offsets
/// unchanged. Through the real hattach path.
#[test]
fn a_failed_splice_leaves_everything_as_received() {
    for mode in [1u8, 2u8] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 6);
        let j = add_journal(&core, id);
        let _ = j.lock().append(&[b'y'; 40]);
        persist::test_install_held(&core, id, 6);
        persist::test_set_launch_off(&core, id, 3);
        persist::test_edit_file(&core, id, |f| {
            f.inst = "i1".into();
            f.outer_token = "TOKOLD".into();
            f.hooks_verified = true;
        });
        persist::test_expect_reattach(&core, id);
        let mut store = blocks::BlockStore::load(id);
        store.open_block("make".into(), 20, 1);
        store.on_pre(Some(0), 1, "/".into(), 30, 1);
        store.on_prompt_start(30, 1);
        core.blocks.lock().insert(id, store);
        let bytes0 = j.lock().tail();
        let len0 = j.lock().absolute_len();
        let recs0 = core.blocks.lock().get(&id).map(|s| s.recs.clone()).expect("store");
        j.lock().fail_splice_for_test = mode;
        let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
        core.on_holder_event(id, 6, persist::HolderAt { abs: len0, alt: false }, &blocks::BlockEvent {
            token: persist::test_htok(&core, id),
            verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
            offset_in_chunk: 0,
        });
        assert_eq!(persist::test_attached(&core, id), Some(false), "premise: the reattach was processed (mode {mode})");
        assert_eq!(j.lock().absolute_len(), len0, "the journal is as received (mode {mode})");
        assert_eq!(j.lock().tail(), bytes0, "a later replay serves exactly the received bytes (mode {mode})");
        let recs = core.blocks.lock().get(&id).map(|s| s.recs.clone()).expect("store");
        assert_eq!(recs, recs0, "the records still describe the journal's bytes (mode {mode})");
        persist::PersistFile::delete(id);
    }
}

/// G2: an adopted orphan (its shells' tokens unknown) is attached as a raw
/// terminal: after the reattach the hooks are NOT live, a hook carrying no
/// token is never accepted, and so `pulse-ctl run`'s gate refuses (it needs
/// live hooks) — nothing is typed into a session nobody identified.
#[test]
fn an_adopted_orphan_is_never_automated() {
    let core = test_core();
    let t = Uuid::new_v4();
    add_ssh_terminal(&core, t);
    let key = persist::host_key("ssh", &["u@h".to_string()]);
    let orphan = Uuid::new_v4();
    persist::vault_put(orphan, &"ab".repeat(32), &key);
    let (_, file) = core.persist_adopt_plan(t, &orphan.to_string()).expect("adoptable");
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 2);
    persist::test_edit_file(&core, id, move |f| *f = file);
    persist::test_expect_reattach(&core, id);
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"o1","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    let ev = blocks::BlockEvent {
        token: persist::test_htok(&core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    };
    // A fresh terminal's store, as launch leaves it (no token known).
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id));
    core.on_holder_event(id, 2, persist::HolderAt { abs: 0, alt: false }, &ev);
    assert_eq!(persist::test_attached(&core, id), Some(false), "premise: the reattach was processed");
    let live = core.blocks.lock().get(&id).map(|s| s.hooks_live);
    assert_eq!(live, Some(false), "a reattach alone never makes the hooks live");
    let tokenless = blocks::BlockEvent {
        token: String::new(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/".into(), native: None },
        offset_in_chunk: 0,
    };
    core.on_block_event(id, 5, tokenless);
    let live = core.blocks.lock().get(&id).map(|s| s.hooks_live);
    assert_eq!(live, Some(false), "a hook carrying no token is never accepted");
    // Through the real controller: `run` is refused, nothing typed.
    assert!(
        matches!(ctl_run(&core, id), CtlBody::Err { ref code, .. } if code == "hooks_unverified"),
        "an adopted orphan is never automated"
    );
}

/// The checkpointed held terminal of the J3 tests: instance i1, its
/// shells' tokens TOKOLD (no nested), bash at depth 0 completion-capable,
/// a quiet prompt on screen.
fn idle_held(core: &Arc<Core>, id: Uuid, verified: bool) {
    add_ssh_terminal(core, id);
    add_session(core, id, 6);
    add_journal(core, id);
    persist::test_install_held(core, id, 6);
    persist::test_edit_file(core, id, move |f| {
        f.inst = "i1".into();
        f.outer_token = "TOKOLD".into();
        f.comp_shells = vec![(0, "bash".into(), true)];
        f.hooks_verified = verified;
        // R10-D: verification is recorded per exact token (a bare legacy
        // `hooks_verified` credits none).
        f.verified_tokens = if verified { vec!["TOKOLD".into()] } else { Vec::new() };
    });
    persist::test_expect_reattach(core, id);
    core.blocks.lock().insert(id, blocks::BlockStore::load(id));
    if let Some(term) = core.sessions.lock().get(&id).map(|s| s.term.clone()) {
        ImmediateProcessor::new().advance(&mut *term.lock(), b"u@h:~$ ");
    }
}

/// An IDLE reattach (a mark matched, nothing ran while away: no hook is
/// re-delivered) — the premise is asserted.
fn idle_reattach(core: &Arc<Core>, id: Uuid) {
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":true,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 6, persist::HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    assert_eq!(persist::test_attached(core, id), Some(false), "premise: the reattach was processed");
    core.persist_end_replay(id, persist::test_epoch(core, id), "complete");
    // The output has been quiet since the attach (the splice rewrote the
    // journal; the quiet clock follows it).
    let len = core.journal(id).map(|j| j.lock().absolute_len()).unwrap_or(0);
    core.test_comp_quiet(id, len);
}

/// J3: a normal reattach to the SAME holder instance whose shells were
/// verified before keeps the hooks live: with NO hook re-delivered and
/// before any command runs, `pulse-ctl run` is not refused and remote
/// completion arms. An unverified identity (G2) still refuses.
#[test]
fn an_idle_reattach_keeps_automation_and_completion() {
    let core = test_core();
    let id = Uuid::new_v4();
    idle_held(&core, id, true);
    idle_reattach(&core, id);
    let (tx, _rx) = sync_channel(16);
    let client = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: 0, self_session: None, proto: 15 });
    assert_eq!(core.comp_arm(&client, id, "/etc", Instant::now()), completion::CompGate::Arm, "completion arms right after an idle reattach");
    let run = ctl_run(&core, id);
    assert!(!matches!(&run, CtlBody::Err { code, .. } if code == "hooks_unverified"), "run is not refused after an idle reattach: {run:?}");
    // Control: the same reattach with an identity never verified stays
    // unautomated until a hook arrives.
    let other = Uuid::new_v4();
    idle_held(&core, other, false);
    idle_reattach(&core, other);
    assert!(matches!(ctl_run(&core, other), CtlBody::Err { ref code, .. } if code == "hooks_unverified"), "unverified identity: refused");
}

/// N6: verification is per EXACT token. A nested token registered (and
/// checkpointed) but never hooked — the daemon died between its durable
/// registration and its first hook — is never verified after the reattach,
/// though the outer shell was (R8 kept one sticky bool and the restore
/// credited it to every token: `run` and prompt waits accepted that shell).
/// Control: its own hook before the crash — verified after it.
#[test]
fn a_token_registered_but_never_hooked_is_not_verified_after_a_crash() {
    for hooked in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        idle_held(&core, id, true);
        idle_reattach(&core, id);
        assert!(core.blocks.lock().get(&id).is_some_and(|s| s.front_verified()), "premise: the outer shell is verified");
        {
            let mut map = core.blocks.lock();
            let s = map.get_mut(&id).expect("store");
            assert_eq!(s.push_nested_token("T2".into()), Some(1), "premise: registered before its hooks are typed");
            if hooked {
                assert!(s.classify_token("T2").is_some(), "control: its own hook spoke");
            }
        }
        core.persist_sync_held(id);
        let file = persist::test_file(&core, id);
        assert_eq!(file.nested_tokens, vec!["T2".to_string()], "premise: the token is durable");
        // The daemon dies; a new one reattaches from that checkpoint.
        let core2 = test_core();
        idle_held(&core2, id, false);
        persist::test_edit_file(&core2, id, move |f| *f = file.clone());
        idle_reattach(&core2, id);
        let (front, outer) = core2.blocks.lock().get(&id).map(|s| (s.front_verified(), s.hooks_live)).expect("store");
        assert!(outer, "{hooked}: the outer shell stays verified");
        assert_eq!(front, hooked, "{hooked}: the nested shell is verified only by its own hook");
        let run = ctl_run(&core2, id);
        assert_eq!(matches!(run, CtlBody::Err { ref code, .. } if code == "hooks_unverified"), !hooked, "{hooked}: run: {run:?}");
        persist::PersistFile::delete(id);
    }
}

/// J3: the first authenticated hook of a held spawn's shells records the
/// verification in its checkpoint (what a later reattach restores).
#[test]
fn an_authenticated_hook_records_verified_identity() {
    let core = test_core();
    let id = Uuid::new_v4();
    idle_held(&core, id, false);
    idle_reattach(&core, id);
    assert!(!persist::PersistFile::load(id).hooks_verified, "premise: never verified");
    core.on_block_event(id, 5, blocks::BlockEvent {
        token: "TOKOLD".into(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/".into(), native: None },
        offset_in_chunk: 0,
    });
    assert!(persist::PersistFile::load(id).hooks_verified, "the checkpoint records the verified identity");
    persist::PersistFile::delete(id);
}

/// J4: the exit's capture of the held shells (tokens read, then held at
/// its contested point) never freezes an identity older than one a nested
/// shell committed meanwhile.
#[test]
fn an_exit_capture_never_freezes_a_stale_identity() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    persist::test_install_held(&core, id, 3);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec![], true);
    let drain = session::exit_drain(id).expect("drain");
    session::drain_settle(&drain, true);
    let (at, go) = testpoint::pause_for("capture", id);
    let c2 = core.clone();
    let ender = std::thread::spawn(move || c2.on_exit(id, 3, Some(0)));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the exit read the tokens and reached its capture");
    core.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("ROOT".into()));
    assert!(core.persist_sync_held(id), "premise: the newer identity was written");
    go.send(()).expect("release");
    ender.join().expect("exit");
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "the capture never wrote the older identity over ROOT");
    persist::PersistFile::delete(id);
}

/// J4: two identity writers racing — shutdown's sync (snapshot taken, held
/// at its contested point before its commit) and a nested shell
/// registering (pushes its token and syncs) — the newer identity survives,
/// in memory and on disk.
#[test]
fn a_stale_identity_snapshot_never_overwrites_a_newer_one() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    persist::test_install_held(&core, id, 4);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUTER".into(), vec![], true);
    let (at, go) = testpoint::pause_for("sync-snapshot", id);
    let c2 = core.clone();
    let shutdown = std::thread::spawn(move || c2.flush_all());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the shutdown sync took its snapshot");
    // The registration commits a newer identity meanwhile.
    core.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("ROOT".into()));
    assert!(core.persist_sync_held(id), "premise: the registration's identity was written");
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "premise: ROOT on disk");
    go.send(()).expect("release");
    shutdown.join().expect("shutdown");
    assert_eq!(persist::PersistFile::load(id).nested_tokens, vec!["ROOT".to_string()], "the older snapshot never overwrote ROOT on disk");
    assert_eq!(persist::test_file(&core, id).nested_tokens, vec!["ROOT".to_string()], "nor in memory");
    persist::PersistFile::delete(id);
}


/// A typed tab whose depth-1 shell (T1) is in front of the episode
/// `ssh -p <port> u@localhost`, persistence allowed for it.
fn typed_episode(core: &Core, id: Uuid) -> String {
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    persist::consent_set(&persist::host_key("ssh", &["-p".into(), port.to_string(), "u@localhost".into()]), true);
    add_typed_tab(core, id, &opener);
    add_session(core, id, 5);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    opener
}

/// J7: a late payload whose episode is in front writes (control); one whose
/// shell RETIRED after it was decided — held at the point right before it
/// takes the writer — types nothing: the verdict is taken under the
/// writer, after the retirement.
#[test]
fn a_late_payload_is_never_typed_after_its_shell_retired() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = typed_episode(&core, id);
    assert!(core.test_send_guarded_payload(id, &opener, b""), "control: the payload of a shell in front is typed");
    let (at, go) = testpoint::pause_for("payload-writer", id);
    let c2 = core.clone();
    let o2 = opener.clone();
    let job = std::thread::spawn(move || c2.test_send_guarded_payload(id, &o2, b"held\r"));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the payload was decided and reached its writer");
    // The depth-1 shell retires (its token popped — what the local prompt's
    // hook does first); the payload's entry itself is left in place, so
    // only the writer-time verdict can stop it.
    core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
    assert!(core.nesthooks.lock().contains_key(&id), "premise: the payload is still armed");
    go.send(()).expect("release");
    assert!(!job.join().expect("job"), "a payload decided before the retirement types nothing after it");
}

/// J7: a late payload whose episode's ssh client is gone (it started over
/// an ssh.exe that no longer runs) types nothing — the payload needs the
/// same transport evidence an upload write does.
#[test]
fn a_late_payload_needs_its_transport() {
    let core = test_core();
    let id = Uuid::new_v4();
    let opener = typed_episode(&core, id);
    assert!(core.test_send_guarded_payload(id, &opener, b""), "control: written with no process evidence (WSL-shaped)");
    core.nesthooks.lock().remove(&id);
    let c2 = core.clone();
    let (at, go) = testpoint::pause_for("payload-writer", id);
    let o2 = opener.clone();
    let job = std::thread::spawn(move || c2.test_send_guarded_payload(id, &o2, b""));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: armed");
    core.test_payload_transport_dead(id);
    go.send(()).expect("release");
    assert!(!job.join().expect("job"), "the episode's ssh is gone: nothing typed");
}

/// J7: an upload step's payload whose episode is gone ends the upload AT
/// ONCE even while it holds what the user typed (that input was for the
/// remote shell: discarded) — never a 150 s input hold.
#[test]
fn a_failed_upload_step_ends_the_upload_even_holding_input() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    let _tok = persist::test_start_upload(id, 7, "T1");
    persist::test_upload_to_arch(id);
    persist::test_hold_input(id, b"typed-for-remote\r");
    // The guard names spawn 6: the terminal restarted (spawn 7 in front).
    let (written, _) = core.test_payload_write(id, 6, b"");
    assert!(!written, "premise: the step's guard failed");
    assert!(!persist::test_upload_present(id), "the upload (and its input hold) ended at once");
}

/// J7: a WSL-family upload (no process evidence) that ends on an AMBIGUOUS
/// failure (the link dropped, the local prompt not seen yet — its step
/// stood down) never releases what the user typed for the remote shell
/// into whatever shell is in front; an upload the remote shell itself
/// verified does release it.
#[test]
fn ambiguous_wsl_failures_never_release_held_input() {
    for (verified, expect_release) in [(false, false), (true, true)] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 7);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
        let tok = persist::test_start_upload(id, 7, "T1");
        persist::test_hold_input(id, b"rm -rf build\r");
        assert!(persist::test_upload_pids_empty(id), "premise: no process evidence (WSL-shaped)");
        if verified {
            persist::test_upload_verified(&core, id, &tok);
        } else {
            persist::test_upload_to_arch(id);
            core.inband_injection_stopped(id);
        }
        let last = persist::test_last_finish(id);
        assert_eq!(last.map(|l| (l.0, l.1)), Some((persist::UpOwner::Owns, 13)), "premise: the upload ended holding the typed bytes, its shell in front (verified={verified})");
        assert_eq!(last.map(|l| l.2), Some(expect_release), "held input released only when the remote shell proved itself (verified={verified})");
    }
}

/// J7: an ssh that dies while the stream waits at its window (no ack can
/// come any more; a cmd tab has no prompt hook to say so) ends the upload
/// from the wait itself — not at the 150 s timeout.
#[test]
fn an_ssh_death_during_the_window_wait_ends_the_upload() {
    use persist::INBAND_WINDOW;
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    let (tx, rx) = std::sync::mpsc::channel();
    persist::TEST_WINDOW_WAIT.lock().get_or_insert_with(HashMap::new).insert(id, tx);
    let lines: Vec<String> = (0..100).map(|_| "#A ) <\r".to_string()).collect();
    let (c2, t2) = (core.clone(), tok.clone());
    let job = std::thread::spawn(move || c2.inband_stream_lines(id, 7, &t2, &lines));
    let _ = rx.recv_timeout(Duration::from_secs(10)).expect("premise: the stream waits at its window");
    assert_eq!(persist::test_upload_sent(id, None), Some(INBAND_WINDOW), "premise: the window is full");
    // Its ssh dies (the evidence it started with is gone).
    persist::test_set_upload_dead(id);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = job.join().expect("job");
        let _ = done_tx.send(r);
    });
    let ended = done_rx.recv_timeout(Duration::from_secs(10)).expect("the stream noticed its dead transport while waiting");
    assert!(!ended, "the stream stopped");
    assert!(!persist::test_upload_present(id), "the upload ended (no 150 s input hold)");
    persist::TEST_WINDOW_WAIT.lock().get_or_insert_with(HashMap::new).remove(&id);
}

/// J14: an OLDER GUI's Hello2 over a real TCP connection, through the
/// production handshake (`handle_client`): it gets an honest `D2C::Error`
/// before anything else — never a Snapshot it cannot read. Control: a
/// current GUI gets its Snapshot.
#[test]
fn an_older_gui_is_refused_over_the_wire() {
    for (proto, refused) in [(crate::protocol::PROTO - 1, true), (crate::protocol::PROTO, false)] {
        let core = test_core();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let c2 = core.clone();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                handle_client(c2, stream, "TOK");
            }
        });
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        let hello = frame_bytes(&C2D::Hello2 { token: "TOK".into(), proto }).expect("frame");
        s.write_all(&hello).expect("hello");
        let first: D2C = read_frame(&mut s).expect("first frame");
        match (refused, first) {
            (true, D2C::Error { message }) => assert!(message.contains("restart Pulse"), "{message}"),
            (false, D2C::Snapshot { .. }) => {}
            (_, other) => panic!("proto {proto}: unexpected first frame {other:?}"),
        }
    }
}

/// G12: a question torn down at the contested point (after the answer read
/// the tab's state, before it claimed the question) is never answered —
/// nothing is recorded.
#[test]
fn a_question_torn_down_before_its_answer_lands_records_nothing() {
    let core = test_core();
    let id = Uuid::new_v4();
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let key = persist::host_key("ssh", &["-p".into(), port.to_string(), "u@localhost".into()]);
    add_typed_tab(&core, id, &opener);
    add_session(&core, id, 5);
    core.persist_ask(id, "u@localhost", &key, true);
    let nonce = shown_nonce(&core, id);
    assert_ne!(nonce, 0, "premise: the question is pending");
    let c2 = core.clone();
    *persist::TEST_BEFORE_CLAIM.lock() = Some(Box::new(move || c2.inband_on_teardown(id, Some(5))));
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), Some(nonce)).is_err());
    assert_eq!(persist::consent_get(&key), None, "a torn-down question records no consent");
}


/// J1: a PTY write that blocks (an upload write on terminal A, held INSIDE
/// its write with A's writer locked) never stalls hook ingestion — neither
/// another terminal's hooks nor A's own shell retirement wait on it. No
/// lock shared with ingest is held across a PTY write. Each hook's progress
/// is an event the test waits for (bounded), not a sleep.
#[test]
fn a_blocked_pty_write_never_stalls_hook_ingest() {
    let core = test_core();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    add_ssh_terminal(&core, a);
    add_ssh_terminal(&core, b);
    let writer_a = add_session(&core, a, 7);
    add_session(&core, b, 3);
    core.nested_open.lock().insert(a);
    core.blocks.lock().entry(a).or_insert_with(|| blocks::BlockStore::load(a)).restore_tokens_all("OUTER".into(), vec!["T1".into()], false);
    core.blocks.lock().entry(b).or_insert_with(|| blocks::BlockStore::load(b)).restore_tokens_all("BTOK".into(), vec![], false);
    let tok = persist::test_start_upload(a, 7, "T1");
    let (inside, go) = testpoint::pause_for("upload-write", a);
    let (c1, t1) = (core.clone(), tok.clone());
    let write = std::thread::spawn(move || c1.inband_write_owned(a, 7, &t1, b"#AAAA ) <\r"));
    inside.recv_timeout(Duration::from_secs(10)).expect("premise: A's write is in progress");
    assert!(writer_a.try_lock().is_none(), "premise: A's writer is held by the blocked write");
    let hook = |token: &str| blocks::BlockEvent {
        token: token.into(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/".into(), native: None },
        offset_in_chunk: 0,
    };
    for (id, token) in [(b, "BTOK"), (a, "OUTER")] {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (c2, ev) = (core.clone(), hook(token));
        std::thread::spawn(move || {
            c2.on_block_event(id, 10, ev);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("a hook of {} waited on a blocked PTY write", if id == b { "another terminal" } else { "the writing terminal" }));
    }
    let (_, nested) = core.blocks.lock().get(&a).map(|s| s.tokens()).expect("store");
    assert!(nested.is_empty(), "A's retirement landed while its write was blocked");
    go.send(()).expect("release");
    let _ = write.join().expect("write");
    assert!(!core.inband_write_owned(a, 7, &tok, b"#AAAA ) <\r"), "after the retirement nothing more is written");
    persist::test_end_upload(a);
}

/// G5: a refused stream write ENDS the upload at once (its input hold
/// must not last to the timeout).
#[test]
fn a_refused_stream_write_ends_the_upload() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    // Premise: its shell is not in front (no nested shell registered).
    let tok = persist::test_start_upload(id, 7, "T1");
    assert!(persist::test_upload_present(id));
    let lines = vec!["#A\r".to_string(); 3];
    assert!(!core.inband_stream_lines(id, 7, &tok, &lines), "the write was refused");
    assert!(!persist::test_upload_present(id), "the upload ended with the refused write");
}


/// G12: an Allow promotes exactly the episode its question was asked
/// about. When another shell is in front by the time the answer lands
/// (the depth-1 token changed), nothing is promoted — the answer is never
/// applied to an episode re-discovered after the fact.
#[test]
fn an_allow_never_promotes_an_episode_other_than_the_one_asked_about() {
    let core = test_core();
    let id = Uuid::new_v4();
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let key = persist::host_key("ssh", &["-p".into(), port.to_string(), "u@localhost".into()]);
    add_typed_tab(&core, id, &opener);
    add_session(&core, id, 5);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], false);
    persist::test_ask_about_episode(&core, id, "u@localhost", &key);
    // Another shell is in front now (its own token), identified as bash.
    if let Some(s) = core.blocks.lock().get_mut(&id) {
        s.restore_tokens_all("OUT".into(), vec!["T2".into()], false);
    }
    persist::test_hooked_bash(id, "T2");
    assert!(core.persist_set_host_consent(id, true, Some("u@localhost"), None).is_ok(), "premise: the answer itself is valid");
    assert!(!persist::test_kill_phase_state(id).1, "no promotion of an episode the question was not about");
}


/// J10: an Allow to a question asked before the shell was identified
/// hooks THAT shell first (control) — but when a same-host successor (a
/// new depth-1 shell, its own token) is in front by the time the claimed
/// answer acts (installed exactly there: after the claim, before the token
/// is read), nothing is armed on the old question's word.
#[test]
fn hook_first_acts_only_on_the_shell_its_question_was_about() {
    for successor in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        let port = 30000 + (id.as_u128() % 20000) as u32;
        let opener = format!("ssh -p {port} u@localhost");
        let key = persist::host_key("ssh", &["-p".into(), port.to_string(), "u@localhost".into()]);
        add_typed_tab(&core, id, &opener);
        add_session(&core, id, 5);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        core.persist_ask(id, "u@localhost", &key, true);
        let nonce = shown_nonce(&core, id);
        let (at, go) = testpoint::pause_for("consent-claimed", id);
        let c2 = core.clone();
        let answer = std::thread::spawn(move || c2.persist_set_host_consent(id, true, Some("u@localhost"), Some(nonce)).is_ok());
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the answer claimed its question");
        if successor {
            if let Some(s) = core.blocks.lock().get_mut(&id) {
                s.restore_tokens_all("OUT".into(), vec!["T2".into()], true);
            }
        }
        go.send(()).expect("release");
        assert!(answer.join().expect("answer"), "premise: the answer was valid (successor={successor})");
        let armed = core.nesthooks.lock().contains_key(&id);
        assert_eq!(armed, !successor, "hooks armed exactly for the shell the question was about (successor={successor})");
    }
}

/// A terminal with a held spawn whose journal holds 40 bytes, launched at
/// offset 10, its checkpoint naming instance i1 with no mark (a markless
/// reattach), its shells TOKOLD / NESTOLD, completion known at depths 0 and
/// 1. Its live store holds `seed` (cmd, start, end) records.
fn markless_held(core: &Core, id: Uuid, seed: &[(&str, u64, Option<u64>)]) {
    add_ssh_terminal(core, id);
    add_session(core, id, 6);
    let j = add_journal(core, id);
    let _ = j.lock().append(&[b'x'; 33]);
    persist::test_install_held(core, id, 6);
    persist::test_set_launch_off(core, id, 10);
    persist::test_edit_file(core, id, |f| {
        f.inst = "i1".into();
        f.mark = None;
        f.outer_token = "TOKOLD".into();
        f.nested_tokens = vec!["NESTOLD".into()];
        f.comp_shells = vec![(0, "bash".into(), true), (1, "bash".into(), true)];
    });
    persist::test_expect_reattach(core, id);
    let mut store = blocks::BlockStore::load(id);
    // (Opened by the shell itself: its hooks carried TOKOLD, and its
    // prompts its own counter — the first prompt is 1, R10-D.)
    let sh = blocks::shell_id("TOKOLD");
    let mut n = 1;
    store.on_pre_from(sh, Some(0), n, "/".into(), 1, 1);
    for (cmd, start, end) in seed {
        store.open_block_from(sh, (*cmd).to_string(), *start, 1);
        if let Some(e) = end {
            n += 1;
            store.on_pre_from(sh, Some(0), n, "/".into(), *e, 1);
            store.on_prompt_start(*e, 1);
        }
    }
    core.blocks.lock().insert(id, store);
}

fn markless_attach(core: &Core, id: Uuid) {
    let json = br#"{"v":2,"created":false,"pid":1,"inst":"i1","since_found":false,"since_bytes":0,"hooks":3,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#;
    core.on_holder_event(id, 6, persist::HolderAt { abs: 40, alt: false }, &blocks::BlockEvent {
        token: persist::test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: "hattach".into(), json: json.to_vec() },
        offset_in_chunk: 0,
    });
    assert!(core.persist_history_hook(id), "premise: a markless history replay is in progress");
}

fn replay(core: &Core, id: Uuid, at: u64, verb: blocks::HookVerb) {
    let token = if matches!(verb, blocks::HookVerb::PromptStart) { String::new() } else { "TOKOLD".into() };
    core.on_block_event(id, at, blocks::BlockEvent { token, verb, offset_in_chunk: 0 });
}

fn pre(cwd: &str) -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: cwd.into(), native: None }
}

/// A prompt hook with the shell's own counter `n` (R10-D: one per prompt,
/// as the shell counts them — a command's open identity is its prompt).
fn pre_n(cwd: &str, n: u32) -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(0), n, cwd: cwd.into(), native: None }
}

fn exec(cmd: &str) -> blocks::HookVerb {
    blocks::HookVerb::Exec { cmd: cmd.into() }
}

/// J2: a markless reattach's re-delivered past has NO live effect. Seeded:
/// completion at depths 0 and 1, `live_cwd`, the CLI block, claude's OPEN
/// block and an older command — all before the splice point. The history
/// (an old outer prompt in another directory, the old commands again) must
/// leave every one of them as it was, in memory and on disk, and add no
/// record (the splice removed none).
#[test]
fn a_markless_replay_has_no_live_effects() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("claude", 6, None)]);
    let epoch = core.blocks.lock().get(&id).map(|s| s.epoch).expect("store");
    core.cli_blocks.lock().insert(id, (epoch, 6));
    persist::test_edit_file(&core, id, move |f| f.cli_block = Some((epoch, 6)));
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.live_cwd = Some("/srv/app".into());
    }
    markless_attach(&core, id);
    let before = core.blocks.lock().get(&id).map(|s| s.recs.clone()).expect("store");
    assert_eq!(before.len(), 2, "premise: nothing past the splice point was removed");
    assert_eq!(core.comp_snapshot(id).len(), 2, "premise: completion restored at depths 0 and 1");
    // The past: an old prompt (depth 0, another directory), the old
    // commands again.
    replay(&core, id, 50, pre_n("/old", 1));
    replay(&core, id, 51, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("ls"));
    replay(&core, id, 70, pre_n("/old", 2));
    replay(&core, id, 71, blocks::HookVerb::PromptStart);
    replay(&core, id, 80, exec("claude"));
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let (recs, open, nested) = core.blocks.lock().get(&id).map(|s| (s.recs.clone(), s.open, s.tokens().1)).expect("store");
    assert_eq!(recs, before, "no record duplicated, none closed or added by the past");
    assert_eq!(open, Some(1), "claude's restored open block stays open");
    assert_eq!(nested, vec!["NESTOLD".to_string()], "the live nested shell is not retired by the past");
    assert_eq!(core.cli_blocks.lock().get(&id).copied(), Some((epoch, 6)), "the CLI block survives");
    let comp = core.comp_snapshot(id);
    assert!(comp.iter().any(|c| c.0 == 1), "depth-1 completion survives in memory: {comp:?}");
    let f = persist::PersistFile::load(id);
    assert!(f.comp_shells.iter().any(|c| c.0 == 1), "and on disk: {:?}", f.comp_shells);
    assert_eq!(f.cli_block, Some((epoch, 6)), "the checkpoint's CLI block survives");
    let cwd = core.state.lock().terminal(id).and_then(|t| t.live_cwd.clone());
    assert_eq!(cwd.as_deref(), Some(std::path::Path::new("/srv/app")), "live_cwd is the present, not the past");
    persist::PersistFile::delete(id);
}

/// J2: the records the markless splice REMOVED (started after the splice
/// point) are rebuilt from the history's tail — exactly those, at their new
/// offsets; the record before the splice point is never duplicated.
#[test]
fn a_markless_replay_rebuilds_only_what_the_splice_removed() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("build", 7, Some(12)), ("make", 13, Some(15))]);
    markless_attach(&core, id);
    let kept: Vec<String> = core.blocks.lock().get(&id).map(|s| s.recs.iter().map(|r| r.cmd.clone()).collect()).expect("store");
    assert_eq!(kept, vec!["ls".to_string(), "build".to_string()], "premise: the splice removed the record past its point");
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 57, exec("build"));
    replay(&core, id, 58, pre_n("/", 3));
    replay(&core, id, 59, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("make"));
    replay(&core, id, 65, pre_n("/", 4));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let recs = core.blocks.lock().get(&id).map(|s| s.recs.clone()).expect("store");
    let cmds: Vec<&str> = recs.iter().map(|r| r.cmd.as_str()).collect();
    assert_eq!(cmds, vec!["ls", "build", "make"], "the removed record is rebuilt, nothing duplicated");
    assert_eq!(recs[1].end_off, Some(10), "a record whose close was cut away ends at the cut (no live shell will close it)");
    assert_eq!((recs[2].start_off, recs[2].end_off), (60, Some(66)), "at the image's offsets, closed");
    persist::PersistFile::delete(id);
}


/// A prompt hook with the shell's own counter `n` (one shell's counter
/// grows by one per command).
fn pre_xn(exit: i64, n: u32) -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(exit), n, cwd: "/".into(), native: None }
}

fn cmds_of(core: &Core, id: Uuid) -> Vec<String> {
    core.blocks.lock().get(&id).map(|s| s.recs.iter().map(|r| r.cmd.clone()).collect()).unwrap_or_default()
}

/// K6: a command run WHILE DETACHED (never seen by Pulse) is adopted from
/// the history although the splice removed nothing (the Pulse lane's
/// markless cut at the launch point keeps every record — R6 adopted
/// "the last 0").
#[test]
fn a_markless_replay_adopts_commands_run_while_detached() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5))]);
    markless_attach(&core, id);
    assert_eq!(cmds_of(&core, id), vec!["ls"], "premise: nothing was removed");
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("deploy"));
    replay(&core, id, 65, pre_n("/", 3));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    assert_eq!(cmds_of(&core, id), vec!["ls", "deploy"], "the unseen command is adopted, nothing duplicated");
    persist::PersistFile::delete(id);
}

/// K6: a retained OPEN record (claude) whose command ENDED while Pulse was
/// away is closed as the history says — not left open forever.
#[test]
fn a_markless_replay_closes_a_command_that_ended_while_detached() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("claude", 6, None)]);
    markless_attach(&core, id);
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("claude"));
    replay(&core, id, 65, pre_xn(3, 3));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let (recs, open) = core.blocks.lock().get(&id).map(|s| (s.recs.clone(), s.open)).expect("store");
    assert_eq!(recs.iter().map(|r| r.cmd.as_str()).collect::<Vec<_>>(), vec!["ls", "claude"], "nothing duplicated");
    assert_eq!((recs[1].exit, recs[1].end_off.is_some(), open), (Some(3), true, None), "claude is closed with its real exit");
    persist::PersistFile::delete(id);
}

/// M8: every record carries the shell that ran it — a live exec hook's
/// record (through the production hook path) and a history record rebuilt
/// from the re-delivered past both name their hook's token's shell.
#[test]
fn records_carry_the_shell_that_ran_them() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    add_journal(&core, id);
    {
        let mut map = core.blocks.lock();
        let s = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
        s.rotate("OUT".into());
        s.restore_tokens_all("OUT".into(), vec!["IN1".into()], true);
    }
    core.nested_open.lock().insert(id);
    // (The nested shell first: the outer one speaking retires it.)
    for (tok, at) in [("IN1", 10u64), ("OUT", 20)] {
        core.on_block_event(id, at, blocks::BlockEvent { token: tok.into(), verb: exec("make"), offset_in_chunk: 0 });
        let shell = core.blocks.lock().get(&id).and_then(|s| s.recs.last().map(|r| r.shell));
        assert_eq!(shell, Some(blocks::shell_id(tok)), "a live record names its shell ({tok})");
    }
    // The history path: adopted records carry their shell too.
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5))]);
    markless_attach(&core, id);
    replay(&core, id, 60, exec("deploy"));
    replay(&core, id, 65, pre("/"));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let last = core.blocks.lock().get(&id).and_then(|s| s.recs.last().cloned()).expect("adopted");
    assert_eq!((last.cmd.as_str(), last.shell), ("deploy", blocks::shell_id("TOKOLD")), "an adopted record names its shell");
    persist::PersistFile::delete(id);
}

/// M8 (Neon 1): a retained OPEN CLI block (claude, the inner CLI Pulse
/// would offer to resume) whose command ended while detached is closed by
/// the history WITH its close side effects: the CLI block and the inner
/// CLI are cleared (R7 closed the record and left the CLI "running").
/// Premise: the CLI block was set before the replay.
#[test]
fn a_cli_that_ended_while_detached_is_no_longer_running() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("claude", 6, None)]);
    let epoch = core.blocks.lock().get(&id).map(|s| s.epoch).expect("store");
    core.cli_blocks.lock().insert(id, (epoch, 6));
    markless_attach(&core, id);
    assert_eq!(core.cli_blocks.lock().get(&id).copied(), Some((epoch, 6)), "premise: the CLI block is set");
    replay(&core, id, 50, exec("ls"));
    replay(&core, id, 55, pre_n("/", 2));
    replay(&core, id, 56, blocks::HookVerb::PromptStart);
    replay(&core, id, 60, exec("claude"));
    replay(&core, id, 65, pre_xn(0, 3));
    replay(&core, id, 66, blocks::HookVerb::PromptStart);
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.recs[1].end_off.is_some()), "premise: the history closed claude");
    assert_eq!(core.cli_blocks.lock().get(&id), None, "the CLI that ended while detached is not running");
    persist::PersistFile::delete(id);
}

/// K6: a record the splice removed AND a newer one never seen: both are
/// adopted, in order (R6 took "the last 1" — the unseen one in the
/// removed one's place).
#[test]
fn a_markless_replay_rebuilds_the_removed_and_adds_the_unseen() {
    let core = test_core();
    let id = Uuid::new_v4();
    markless_held(&core, id, &[("ls", 2, Some(5)), ("build", 7, Some(12)), ("make", 13, Some(15))]);
    markless_attach(&core, id);
    assert_eq!(cmds_of(&core, id), vec!["ls", "build"], "premise: the splice removed make");
    for (k, (at, c)) in [(50, "ls"), (57, "build"), (60, "make"), (70, "deploy")].into_iter().enumerate() {
        replay(&core, id, at, exec(c));
        replay(&core, id, at + 3, pre_n("/", k as u32 + 2));
        replay(&core, id, at + 4, blocks::HookVerb::PromptStart);
    }
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    assert_eq!(cmds_of(&core, id), vec!["ls", "build", "make", "deploy"], "the removed one rebuilt, the unseen one added");
    persist::PersistFile::delete(id);
}

/// K6: a TYPED reattach whose splice does not run (an incomplete image):
/// its history still keeps the commands run while detached (R6: no
/// scratch existed, every replayed hook was dropped).
#[test]
fn a_typed_markless_replay_without_a_splice_keeps_unseen_commands() {
    let core = test_core();
    let id = Uuid::new_v4();
    let sid = typed_held_markless_attach(&core, id);
    assert!(core.persist_history_hook(id), "premise: a markless history replay is in progress");
    let before = cmds_of(&core, id);
    let token = core.blocks.lock().get(&id).and_then(|s| s.tokens().1.last().cloned()).expect("premise: the subtree's token");
    core.on_block_event(id, 90, blocks::BlockEvent { token: token.clone(), verb: exec("deploy"), offset_in_chunk: 0 });
    core.on_block_event(id, 93, blocks::BlockEvent { token, verb: pre("/"), offset_in_chunk: 0 });
    core.persist_end_replay(id, persist::test_epoch(&core, id), "complete");
    let after = cmds_of(&core, id);
    assert_eq!(after.len(), before.len() + 1, "one record added: {after:?}");
    assert_eq!(after.last().map(String::as_str), Some("deploy"), "the command run while detached is kept");
    persist::PersistFile::delete(sid);
}

fn state_on_disk(core: &Core) -> serde_json::Value {
    serde_json::from_slice(&std::fs::read(&core.state_file).expect("state file")).expect("state json")
}

/// K8: `state.json` is never written (nor fsynced) under the `state` lock,
/// through the production savers of each shape — a closure mutation
/// (`mutate`, every C2D edit), a matched change (`do_resize`) and a
/// change-gated block (`set_reconnecting_flag`). Each is paused INSIDE its
/// own file write (keyed to this core's file): the state lock is free
/// meanwhile, and the file then holds the change.
#[test]
fn a_state_save_never_writes_under_the_state_lock() {
    use crate::state::state_file::TEST_IN_WRITE;
    type Saver = Box<dyn FnOnce(&Core) + Send>;
    type Check = Box<dyn Fn(&serde_json::Value) -> bool>;
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let savers: Vec<(&str, Saver, Check)> = vec![
        ("mutate", Box::new(|c: &Core| c.mutate(|s| s.next_order = 4242)), Box::new(|v| v["next_order"] == 4242)),
        ("resize", Box::new(move |c: &Core| c.do_resize(id, 101, 33)), Box::new(|v| v["terminals"][0]["last_cols"] == 101)),
        ("reconnecting flag", Box::new(move |c: &Core| c.set_reconnecting_flag(id, true)), Box::new(|v| v["terminals"][0]["reconnecting"] == true)),
    ];
    for (what, save, check) in savers {
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        TEST_IN_WRITE.lock().get_or_insert_with(Default::default).insert(
            core.state_file.clone(),
            Box::new(move || {
                let _ = paused_tx.send(());
                let _ = go_rx.recv();
            }),
        );
        let c2 = core.clone();
        let saver = std::thread::spawn(move || save(&c2));
        paused_rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("premise: {what}'s write is held inside the file write"));
        assert!(core.state.try_lock().is_some(), "{what}: the state lock is free while the file is written");
        go_tx.send(()).expect("release");
        join_within(saver, 10, what);
        assert!(check(&state_on_disk(&core)), "{what}: the file holds the change");
    }
    let _ = std::fs::remove_file(&core.state_file);
}

/// K8: a failed write is reported (to the caller, and by the production
/// saver to the user), never counted as persisted, leaves no temp copy —
/// and the next save writes the state.
#[test]
fn a_failed_state_write_is_reported_and_the_next_save_writes() {
    use crate::state::state_file::{persisted, TEST_FAIL};
    let core = test_core();
    let path = core.state_file.clone();
    TEST_FAIL.lock().get_or_insert_with(Default::default).insert(path.clone());
    let r = {
        let mut s = core.state.lock();
        s.next_order = 7;
        core.state_snapshot(&s)
    }
    .write();
    assert!(r.as_ref().is_err_and(|e| e.to_string().contains("injected")), "the failure is returned: {r:?}");
    assert!(!path.exists(), "premise: nothing reached the disk");
    assert_eq!(persisted(&path), 0, "a failed write is never counted as persisted");
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let leftovers: Vec<String> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&name) && n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "a failed write leaves no temp copy: {leftovers:?}");
    // The production saver reports it to the user.
    assert_eq!(core.last_error_ms.load(Ordering::SeqCst), 0, "premise: nothing reported yet");
    core.mutate(|s| s.next_order = 8);
    assert_ne!(core.last_error_ms.load(Ordering::SeqCst), 0, "mutate reported the failed save");
    assert!(!path.exists());
    // L: the failed save is RETRIED by the flush tick's coalesced save once
    // the disk works again — no further change needed to trigger it.
    TEST_FAIL.lock().get_or_insert_with(Default::default).remove(&path);
    core.pump_state_save(Instant::now() + Duration::from_secs(5));
    assert_eq!(state_on_disk(&core)["next_order"], 8, "the failed save is retried");
    core.mutate(|s| s.next_order = 9);
    assert_eq!(state_on_disk(&core)["next_order"], 9, "the next save writes");
    assert!(persisted(&path) > 0);
    let _ = std::fs::remove_file(&path);
}

/// K8: an older snapshot never overwrites a newer one on disk (it answers
/// Ok: a newer snapshot of the same state is there), and saves racing from
/// many threads end with the file equal to the state in memory.
#[test]
fn an_older_state_snapshot_never_overwrites_a_newer_one() {
    let core = test_core();
    let older = {
        let mut s = core.state.lock();
        s.next_order = 1;
        core.state_snapshot(&s)
    };
    let newer = {
        let mut s = core.state.lock();
        s.next_order = 2;
        core.state_snapshot(&s)
    };
    assert!(older.seq() < newer.seq(), "sequences follow the order the state changed in");
    newer.write().expect("newer");
    older.write().expect("Ok: a newer snapshot of the same state is on disk");
    assert_eq!(state_on_disk(&core)["next_order"], 2, "the older snapshot did not overwrite it");
    let gate = Arc::new(std::sync::Barrier::new(8));
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            let (c, g) = (core.clone(), gate.clone());
            std::thread::spawn(move || {
                g.wait();
                for _ in 0..20 {
                    c.mutate(|s| s.next_order += 1);
                }
            })
        })
        .collect();
    for j in jobs {
        join_within(j, 30, "saver");
    }
    let mem = core.state.lock().next_order;
    assert_eq!(mem, 2 + 8 * 20);
    assert_eq!(state_on_disk(&core)["next_order"], mem, "the file holds the newest state");
    let _ = std::fs::remove_file(&core.state_file);
}

/// K8: a crashed write's temp copy has the shape the startup sweep removes.
#[test]
fn a_state_temp_copy_is_swept_after_a_crash() {
    let name = crate::state::state_file::test_temp_name(&crate::state::state_path());
    assert_eq!(privfile::temp_writer_pid(&name), Some(std::process::id()), "{name}");
}

/// G11: an exit's capture of the held shells (persist, completion and a
/// checkpoint write) never runs with `blocks` held — the production path is
/// held exactly inside `persist_capture_held`.
#[test]
fn the_exit_capture_never_runs_with_blocks_held() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    persist::test_install_held(&core, id, 3);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id));
    let drain = session::exit_drain(id).expect("drain");
    session::drain_settle(&drain, true);
    let (reached, go) = testpoint::pause_for("capture", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.on_exit(id, 3, Some(0)));
    reached.recv_timeout(Duration::from_secs(10)).expect("premise: the exit reached the capture");
    assert!(core.blocks.try_lock().is_some(), "`blocks` is held through the capture");
    go.send(()).expect("go");
    job.join().expect("exit");
}

/// K14: the exit capture builds its snapshot of the held shells one leaf
/// at a time — paused INSIDE the completion read (where R6 still held the
/// `blocks` guard of the struct initializer), no sibling leaf is held:
/// `blocks`, `nested_open`, `cli_blocks` are all free. Then the same for the
/// live-shell read every sync and certification uses.
#[test]
fn the_held_shells_snapshot_never_nests_its_leaf_locks() {
    for path in ["capture", "sync"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        persist::test_install_held(&core, id, 3);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["N1".into()], true);
        let (reached, go) = testpoint::pause_for("completion", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || {
            if path == "capture" {
                c2.persist_capture_held(id, ("OUT".into(), vec!["N1".into()]), vec![], None, false);
            } else {
                c2.persist_sync_held(id);
            }
        });
        reached.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("premise ({path}): the snapshot reached its completion read"));
        assert!(core.blocks.try_lock().is_some(), "({path}) `blocks` is not held across the completion read");
        assert!(core.nested_open.try_lock().is_some(), "({path}) `nested_open` is free");
        assert!(core.cli_blocks.try_lock().is_some(), "({path}) `cli_blocks` is free");
        go.send(()).expect("go");
        join_within(job, 10, path);
        persist::PersistFile::delete(id);
    }
}

/// L: a stream whose FINAL Enter is refused (the upload lost its shell
/// after its last line) ends the upload at once — not at the timeout.
#[test]
fn a_refused_final_enter_ends_the_upload() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_session(&core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
    let tok = persist::test_start_upload(id, 7, "T1");
    persist::test_set_upload_dead(id);
    assert!(persist::test_last_finish(id).is_none(), "premise: the upload is still running");
    core.inband_final_enter(id, 7, &tok, 3);
    assert!(persist::test_last_finish(id).is_some(), "a refused final Enter ends the upload");
}

/// G11: a journal's first open takes `state` BEFORE the journals map —
/// never the map while waiting for `state` (the reverse of every other
/// path). `state` is held at the moment the open reaches its insert.
#[test]
fn a_journal_open_never_holds_the_map_while_waiting_for_state() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    // The open is held INSIDE its lock region: `state` taken, the map not
    // yet — the only order that cannot deadlock with a delete (state, then
    // the map). Deterministic: no waiting for a non-event.
    let (reached, go) = testpoint::pause_for("journal-insert", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.journal(id).is_ok());
    reached.recv_timeout(Duration::from_secs(10)).expect("premise: the open reached its insert");
    assert!(core.state.try_lock().is_none(), "premise: the open holds `state`");
    assert!(core.journals.try_lock().is_some(), "the journals map is taken before `state` (the inverted order)");
    go.send(()).expect("go");
    assert!(join_within(job, 10, "the open never finished"));
}

/// J15: a block store is read from its sidecar (file I/O) with the
/// global `blocks` lock FREE — held exactly inside the load of a journal's
/// first open.
#[test]
fn a_block_store_is_never_loaded_under_the_blocks_lock() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let (at, go) = testpoint::pause_for("block-load", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.journal(id).is_ok());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the first open reached the sidecar load");
    assert!(core.blocks.try_lock().is_some(), "the blocks map is held across a sidecar read");
    go.send(()).expect("go");
    assert!(join_within(job, 10, "the open never finished"));
}

/// J15: the post-spawn catch-up resize (a Resize that landed while the
/// process spawned) runs with the global `state` lock FREE — a ConPTY call
/// is never made under it — and the PTY ends at the size `state` holds.
/// Through `launch`, held exactly at the resize.
#[test]
fn the_catch_up_resize_never_runs_under_the_state_lock() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    if let Some(t) = core.state.lock().terminal_mut(id) {
        t.kind = TermKind::Custom;
        t.program = "cmd.exe".into();
        t.args = vec!["/d".into(), "/k".into()];
        t.status = TermStatus::Dead;
        t.cwd = std::env::temp_dir();
        t.last_cols = 80;
        t.last_rows = 24;
    }
    let (spawned, go1) = testpoint::pause_for("launch-spawned", id);
    let (resizing, go2) = testpoint::pause_for("catch-up-resize", id);
    let c2 = core.clone();
    let launcher = std::thread::spawn(move || c2.launch(id));
    spawned.recv_timeout(Duration::from_secs(20)).expect("premise: the process spawned (at 80x24)");
    // A Resize lands while the session is not published yet: state only.
    core.do_resize(id, 100, 30);
    go1.send(()).expect("go");
    resizing.recv_timeout(Duration::from_secs(20)).expect("premise: launch reached its catch-up resize");
    assert!(core.state.try_lock().is_some(), "the catch-up resize runs under the state lock");
    go2.send(()).expect("go");
    join_within(launcher, 20, "launch never finished");
    let size = core.sessions.lock().get(&id).map(|s| {
        use alacritty_terminal::grid::Dimensions;
        let t = s.term.lock();
        (t.columns(), t.screen_lines())
    });
    assert_eq!(size, Some((100, 30)), "the PTY ends at the size state holds");
    let gone = core.sessions.lock().remove(&id);
    if let Some(mut s) = gone {
        let _ = s.killer.kill();
    }
}

/// G11: the debug dump never waits for a PTY master (a ResizePseudoConsole
/// can block it) while holding `sessions`.
#[test]
fn the_debug_dump_never_holds_sessions_while_waiting_for_a_master() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    let master = core.sessions.lock().get(&id).map(|s| s.master.clone()).expect("session");
    let m = master.lock();
    let reached = testpoint::arm_for("debug-master", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.handle_message(&gui_client(16), C2D::DebugDump));
    assert_never_holds_while_waiting("master", "sessions", &core.sessions, job, reached, move || drop(m));
}

#[path = "r10_d_tests.rs"]
mod r10_d_tests;

#[path = "r10_int_tests.rs"]
mod r10_int_tests;

#[path = "r11_cd_tests.rs"]
mod r11_cd_tests;

#[path = "r11_int_tests.rs"]
mod r11_int_tests;

#[path = "r12_cd_tests.rs"]
mod r12_cd_tests;

#[path = "r13_cd_tests.rs"]
mod r13_cd_tests;

#[path = "r13_int_tests.rs"]
mod r13_int_tests;

#[path = "r14_cd_tests.rs"]
mod r14_cd_tests;

#[path = "r14_int_tests.rs"]
mod r14_int_tests;

#[path = "r15_cd_tests.rs"]
mod r15_cd_tests;

#[path = "r15_int_tests.rs"]
mod r15_int_tests;

/// R16 CI: a test process never touches the user's data dir, whatever ran
/// first in it (nextest runs each test alone, in its own process).
#[cfg(test)]
mod data_dir_isolation {
    /// The child: a fresh test process started WITHOUT `TC_DATA_DIR` — its
    /// very first look at the data dir is already the isolated one.
    #[test]
    #[ignore]
    fn data_dir_isolation_child() {
        if std::env::var_os("PULSE_DATADIR_CHILD").is_none() {
            return;
        }
        assert!(std::env::var_os("TC_DATA_DIR").is_none(), "premise: started without TC_DATA_DIR");
        let d = crate::state::journals_dir();
        let user = dirs::data_local_dir().map(|b| b.join("Pulse")).unwrap_or_default();
        assert!(!d.starts_with(&user), "a test process reached the user's data dir: {d:?}");
        assert!(d.starts_with(std::env::temp_dir()), "isolated under the temp dir: {d:?}");
        assert!(crate::state::data_dir_overridden(), "and it counts as overridden (no Run key, no autostart)");
        println!("ISOLATED-CHILD-OK");
    }

    #[test]
    fn a_test_process_never_uses_the_users_data_dir() {
        let out = crate::hidden_command(std::env::current_exe().expect("exe"))
            .args(["daemon::lockorder_tests::data_dir_isolation::data_dir_isolation_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env_remove("TC_DATA_DIR")
            .env("PULSE_DATADIR_CHILD", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("child");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("ISOLATED-CHILD-OK"), "{text}\n{}", String::from_utf8_lossy(&out.stderr));
    }
}

