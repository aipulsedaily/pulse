//! Polish round 2, integration: the follow-ups r2-06 reported in files no
//! section owned (`waiters.rs`, `journal.rs`, `protocol.rs`,
//! `completion.rs`). Each test fails with its fix reverted.

use super::lockorder_tests::test_core;
use super::waiters::{Matcher, OutputWaiter, Waiter, WaiterKind};
use super::*;
use crate::protocol::{CtlBody, CtlRequest, WaitCond, WaitHit};

/// A socketless controller whose replies the test reads.
fn listening_client() -> (Arc<ClientConn>, std::sync::mpsc::Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel(CLIENT_QUEUE_DEPTH);
    let c = Arc::new(ClientConn {
        tx,
        attached: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        scope: SCOPE_FULL,
        self_session: None,
        proto: 0,
        sock: None,
        token: None,
    });
    (c, rx)
}

fn replies(rx: &std::sync::mpsc::Receiver<Arc<[u8]>>) -> Vec<D2C> {
    rx.try_iter().map(|f| bincode::deserialize::<D2C>(&f[4..]).expect("a D2C frame")).collect()
}

fn listed(core: &Core, c: &Arc<ClientConn>, req_id: u64, id: Uuid, kind: WaiterKind, deadline_ms: u64) {
    let w = Waiter { client: Arc::downgrade(c), req_id, id, deadline_ms, kind };
    core.push_waiter(w).expect("listed");
}

fn set_status(core: &Core, id: Uuid, status: TermStatus, asleep: bool) {
    let mut st = core.state.lock();
    let t = st.terminal_mut(id).expect("terminal");
    t.status = status;
    t.asleep = asleep;
}

fn err_code(rs: &[D2C], req_id: u64) -> Option<String> {
    rs.iter().find_map(|r| match r {
        D2C::Ctl { req_id: q, body: CtlBody::Err { code, .. } } if *q == req_id => Some(code.clone()),
        _ => None,
    })
}

/// A Prompt / BlockClose / Output waiter listed just after its terminal's
/// exit (or sleep) sweep already ran can never resolve truthfully. The
/// post-push recheck read the blocks map alone, so a `wait --prompt` racing
/// an exit answered `Prompt` on a dead terminal; the others parked to their
/// timeout. Now each fails with the cause ("exited" / "asleep").
#[test]
fn a_wait_listed_after_its_terminal_ended_fails_with_the_cause() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let _j = super::lockorder_tests::add_journal(&core, id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id));
    let (c, rx) = listening_client();
    let far = now_ms() + 60_000;

    // Prompt, dead: the dangling record just closed (open is None).
    set_status(&core, id, TermStatus::Dead, false);
    listed(&core, &c, 1, id, WaiterKind::Prompt, far);
    core.recheck_prompt_after_push(&c, 1, id);
    let rs = replies(&rx);
    assert!(
        !rs.iter().any(|r| matches!(r, D2C::Ctl { body: CtlBody::Waited { hit: WaitHit::Prompt }, .. })),
        "a dead terminal never answers Prompt: {rs:?}"
    );
    assert_eq!(err_code(&rs, 1).as_deref(), Some("exited"));

    // BlockClose, asleep: no close to report.
    set_status(&core, id, TermStatus::Running, true);
    listed(&core, &c, 2, id, WaiterKind::BlockClose { after_off: 0, run_tail: None }, far);
    core.recheck_block_close_after_push(&c, 2, id, 0);
    assert_eq!(err_code(&replies(&rx), 2).as_deref(), Some("asleep"));

    // Output, dead, its journal gap consumed with no match.
    set_status(&core, id, TermStatus::Dead, false);
    let ow = OutputWaiter::new(Matcher::Substring("never".into()));
    listed(&core, &c, 3, id, WaiterKind::Output(ow), far);
    core.recheck_output_after_push(&c, 3, id);
    assert_eq!(err_code(&replies(&rx), 3).as_deref(), Some("exited"));
    assert_eq!(core.waiters.lock().len(), 0, "nothing parks");

    // Control: a live terminal keeps its waiters parked.
    set_status(&core, id, TermStatus::Running, false);
    listed(&core, &c, 4, id, WaiterKind::BlockClose { after_off: 0, run_tail: None }, far);
    core.recheck_block_close_after_push(&c, 4, id, 0);
    assert!(replies(&rx).is_empty());
    assert_eq!(core.waiters.lock().len(), 1, "a live terminal's wait stays listed");
}

/// The Output recheck runs with its waiter CLAIMED, where the timeout sweep
/// cannot see it: a past-deadline waiter must answer `timeout` instead of
/// being scanned and re-listed (under a flood the claim loop could
/// otherwise outlive the wait's own deadline).
#[test]
fn the_output_recheck_honours_the_deadline() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let _j = super::lockorder_tests::add_journal(&core, id); // "hello\r\n": a gap
    let (c, rx) = listening_client();
    let ow = OutputWaiter::new(Matcher::Substring("never".into()));
    listed(&core, &c, 7, id, WaiterKind::Output(ow), now_ms().saturating_sub(1));
    core.recheck_output_after_push(&c, 7, id);
    assert_eq!(err_code(&replies(&rx), 7).as_deref(), Some("timeout"));
    assert_eq!(core.waiters.lock().len(), 0);
}

/// An offset scan that starts before a compaction's cut reads from the
/// journal's base, and must COUNT from there: counting from the stale
/// offset re-read (and re-fed) the same first window again and again, so
/// text repeated itself into false matches — here `abc` held once matched
/// `abcabc`. Both the registration scan (`--from 0`) and the post-push
/// recheck walk this way.
#[test]
fn offset_scans_count_from_the_journal_base() {
    let core = test_core();
    let id = Uuid::new_v4();
    super::lockorder_tests::add_ssh_terminal(&core, id);
    let path = crate::state::data_dir().join(format!("r2int-{id}.log"));
    let mut j = super::journal::Journal::open_path(path, 1000).expect("journal");
    let _ = j.append(b"abc");
    assert_eq!(j.base(), 1000);
    core.journals.lock().insert(id, Arc::new(Mutex::new(j)));
    let (c, rx) = listening_client();
    // Registration scan from 0 (before the base).
    let cond = WaitCond::OutputMatch { pattern: "abcabc".into(), regex: false, from_off: Some(0) };
    core.handle_ctl(&c, 1, CtlRequest::Wait { id, cond, timeout_ms: 60_000 });
    let rs = replies(&rx);
    assert!(
        !rs.iter().any(|r| matches!(r, D2C::Ctl { body: CtlBody::Waited { .. }, .. })),
        "text held once never matches twice: {rs:?}"
    );
    // The post-push recheck, a waiter fed to a pre-base offset.
    let ow = OutputWaiter::new(Matcher::Substring("abcabc".into()));
    listed(&core, &c, 2, id, WaiterKind::Output(ow), now_ms() + 60_000);
    core.recheck_output_after_push(&c, 2, id);
    let rs = replies(&rx);
    assert!(
        !rs.iter().any(|r| matches!(r, D2C::Ctl { req_id: 2, body: CtlBody::Waited { .. } })),
        "the recheck counts from the base too: {rs:?}"
    );
}

/// Every hooked terminal has completion state, and every io candidate gets
/// a terminal-io lane (a thread waking 4×/s). Only bash can use the query
/// lane, so a local pwsh/cmd tab — whose `init` names no shell — gets none;
/// a bash shell does, at any depth (a typed ssh from that same tab).
#[test]
fn only_terminals_with_completion_work_get_an_io_lane() {
    let core = test_core();
    let (pwsh, bash) = (Uuid::new_v4(), Uuid::new_v4());
    core.comp_on_init(pwsh, 0, 0, "");
    core.comp_on_init(bash, 0, 0, "bash");
    let ids = core.io_candidates();
    assert!(!ids.contains(&pwsh), "a local pwsh tab has no completion io");
    assert!(ids.contains(&bash), "a bash shell may be queried");
    core.comp_on_init(pwsh, 0, 1, "bash");
    assert!(core.io_candidates().contains(&pwsh), "a typed ssh into bash may be queried");
}