//! Round 13, section B: the typed lane's gate (typed-ssh persistence is
//! OFF unless the daemon runs with `PULSE_TYPED_LANE=1`), and the shared
//! persist.rs items — an instance change (B2), owner-versioned post-settle
//! effects (B3), a late remote end (B4), the direct-save order (B5) and the
//! status notices (B6). Production paths; interleavings forced with
//! testpoints (never a sleep; R14: each negative contention observation
//! has a witness that the competing worker reached the disputed
//! acquisition and found it held);
//! every premise asserted; each test fails when the fix it pins is reverted
//! (the mutations are recorded in `scratchpad/r13-b.md`).
//!
//! A child of `persist` (registered there), like `r12_b1_tests`.

use super::*;
use crate::daemon::lockorder_tests::{
    add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, require_embedded_holders, test_core,
};
use crate::daemon::{blocks, remote_probe, testpoint, ClientConn, Core};
use std::sync::atomic::AtomicBool;

// ───────────────────────────── fixtures ─────────────────────────────

/// A pwsh tab (spawn 5) whose typed ssh is in front: its depth-1 login
/// shell carries `login`, the tab's own shell `OUT`; the host's consent is
/// `consent` (None: never asked). Returns (typed session id, host key,
/// opener).
fn typed_tab_with(core: &Arc<Core>, id: Uuid, login: &str, consent: Option<bool>) -> (Uuid, String, String) {
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
    let key = host_key("ssh", &args);
    require_embedded_holders(&args);
    add_typed_tab(core, id, &opener);
    add_session(core, id, 5);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![login.into()], true);
    if let Some(c) = consent {
        consent_set(&key, c);
    }
    (typed_session_id(id, &key), key, opener)
}

fn typed_tab(core: &Arc<Core>, id: Uuid, login: &str) -> (Uuid, String) {
    let (sid, key, _) = typed_tab_with(core, id, login, Some(true));
    (sid, key)
}

/// The production promotion of the episode in front: its runtime's epoch.
fn promote(core: &Arc<Core>, id: Uuid) -> u64 {
    let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
    core.typed_arm(ep);
    core.persist.lock().get(&id).filter(|r| r.typed.is_some()).map(|r| r.epoch).expect("premise: promoted")
}

fn holder_at(core: &Core, id: Uuid, gen: u64, abs: u64, verb: &str, json: &str) {
    core.on_holder_event(id, gen, HolderAt { abs, alt: false }, &blocks::BlockEvent {
        token: test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: verb.into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

fn attach_json_full(created: bool, inst: &str, complete: bool) -> String {
    format!(
        r#"{{"v":2,"created":{created},"pid":1,"inst":"{inst}","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":{complete}}}"#
    )
}

fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
    core.on_block_event(id, 5, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn init_verb() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() }
}

fn scope(core: &Core, id: Uuid, token: &str) -> Option<blocks::HookScope> {
    core.blocks.lock().get(&id).and_then(|s| s.scope_of(token))
}

fn accepted_at(core: &Core, id: Uuid, token: &str) -> Option<usize> {
    match scope(core, id, token) {
        Some(blocks::HookScope::Nested { depth }) => Some(depth),
        _ => None,
    }
}

fn status(core: &Core, id: Uuid) -> Option<crate::state::PersistStatus> {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone())
}

fn note(core: &Core, id: Uuid) -> String {
    status(core, id).map(|s| s.note).unwrap_or_default()
}

const ACK: &str = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;

fn cli(adapter: &str) -> crate::state::InnerCli {
    crate::state::InnerCli {
        adapter: adapter.into(),
        resume_token: None,
        confidence: crate::state::CliConfidence::Explicit,
        cwd: "/".into(),
        nested: false,
        token_self_reported: false,
    }
}

fn sidecar(key: (u32, u64)) -> remote_probe::ProbeSidecar {
    remote_probe::ProbeSidecar { adapter: "claude".into(), cwd: "/".into(), block_key: key, taken_ms: 0, listings: Vec::new(), overflow: false, holder: String::new() }
}

fn inner_cli(core: &Core, id: Uuid) -> Option<crate::state::InnerCli> {
    core.state.lock().terminal(id).and_then(|t| t.inner_cli.clone())
}

fn subscribed_client(core: &Core, id: Uuid) -> std::sync::mpsc::Receiver<Arc<[u8]>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let mut attached = HashSet::new();
    attached.insert(id);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(attached), alive: AtomicBool::new(true), sock: None, token: None, scope: 0, self_session: None, proto: 12 });
    core.clients.lock().push(c);
    rx
}


// ───────────────────── B1: THE GATE ─────────────────────

/// The flag itself: only exactly `1` opts in — unset, empty, `0`, `true`,
/// ` 1` are off; and the per-terminal predicate reads it.
#[test]
fn only_pulse_typed_lane_1_opts_into_the_typed_lane() {
    for off in [None, Some(""), Some("0"), Some("true"), Some(" 1"), Some("1 "), Some("yes")] {
        assert!(!typed_lane_flag(off), "{off:?} must leave the typed lane off");
    }
    assert!(typed_lane_flag(Some("1")));
    assert_eq!(TYPED_LANE_ENV, "PULSE_TYPED_LANE");
    let id = Uuid::new_v4();
    test_typed_lane_env(id, None);
    assert!(!typed_lane_on(id), "unset: off");
    test_typed_lane_env(id, Some("0"));
    assert!(!typed_lane_on(id), "0: off");
    test_typed_lane_env(id, Some("1"));
    assert!(typed_lane_on(id), "1: on");
}

/// THE GATE, the production hook path: a typed `ssh host` in a pwsh tab
/// lands in a hooked bash (its depth-1 `init`), persistence ALLOWED for the
/// host — with `PULSE_TYPED_LANE` unset NOTHING of the lane happens: no
/// promotion flagged or armed, no runtime, no payload armed, no checkpoint
/// written, no question, nothing typed, the login shell not even recorded.
/// A host never asked about gets no question either. Control: with the
/// flag set, the same init promotes.
#[test]
fn with_the_typed_lane_unset_a_typed_ssh_is_never_promoted_or_asked_about() {
    for (lane, consent) in [(None, Some(true)), (None, None), (Some("1"), Some(true))] {
        let core = test_core();
        let id = Uuid::new_v4();
        test_typed_lane_env(id, lane);
        let (sid, _, _) = typed_tab_with(&core, id, "L1", consent);
        PersistFile::test_reset(sid);
        let written = capture_writes(&core, id);
        hook(&core, id, "L1", init_verb());
        assert_eq!(accepted_at(&core, id, "L1"), Some(1), "premise: the login shell's init was accepted at depth 1");
        if lane.is_some() {
            assert!(test_is_typed(&core, id), "control: with the flag set the init promotes");
            PersistFile::test_reset(sid);
            continue;
        }
        assert!(!test_is_typed(&core, id), "({consent:?}) no typed runtime");
        assert!(!typed_promotion_is_pending(id), "({consent:?}) no promotion flagged");
        assert!(!TYPED_ARMING.lock().as_ref().is_some_and(|m| m.contains_key(&id)), "({consent:?}) no promotion reserved");
        assert!(!core.nesthooks.lock().contains_key(&id), "({consent:?}) no payload armed");
        assert!(!test_upload_present(id), "({consent:?}) no upload");
        assert!(!test_checkpoint_path(sid).exists(), "({consent:?}) no typed checkpoint written");
        assert!(asked_get(id).is_none() && status(&core, id).is_none(), "({consent:?}) no question, no status: {:?}", status(&core, id));
        assert!(!hooked_bash_is(id, "L1"), "({consent:?}) the login shell is not even recorded");
        assert!(written.lock().is_empty(), "({consent:?}) nothing typed");
        // The submit after a password prompt (the re-arm / ask path).
        core.typed_note_credential_standdown(id);
        core.typed_after_submit(id);
        assert!(!core.nesthooks.lock().contains_key(&id) && asked_get(id).is_none(), "({consent:?}) no re-arm, no question after a submit");
        assert!(written.lock().is_empty(), "({consent:?}) still nothing typed");
    }
}

/// THE GATE, every direct entry point below the hook: with the flag unset
/// a promotion (`typed_arm` — the kill phase's "done", an upload's end, a
/// requeue), an upload start, a late payload's guard (armed or at writer
/// time), the question, the answer, and the typed session list / orphan /
/// adopt / end transport all refuse — and nothing is typed or recorded.
/// Controls with the flag set.
#[test]
fn with_the_typed_lane_unset_no_typed_entry_point_arms_or_records_anything() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (sid, key, opener) = typed_tab_with(&core, id, "L1", None);
    PersistFile::test_reset(sid);
    let written = capture_writes(&core, id);
    let ep = core.typed_episode(id, 1).expect("premise: the episode is in front");
    // The question.
    test_typed_lane_env(id, None);
    core.persist_ask(id, "localhost", &key, true);
    assert!(asked_get(id).is_none() && status(&core, id).is_none(), "no question is shown");
    // An answer (pulse-ctl or GUI) records nothing.
    let r = core.persist_set_host_consent(id, true, Some("u@localhost"), None);
    assert!(matches!(&r, Err(("typed_lane_off", _))), "the answer is refused: {r:?}");
    assert_eq!(consent_get(&key), None, "no consent recorded");
    // From here persistence is ALLOWED for the host (an opted-in run's
    // answer): only the gate decides.
    consent_set(&key, true);
    // A late payload's guard: control with the flag set (armed, and its
    // writer-time check passes), then unset.
    test_typed_lane_env(id, Some("1"));
    let guard = core.payload_guard(id, 1, "L1".into(), &opener).expect("control: the guard arms with the flag set");
    assert!(core.payload_guard_check(id, &guard).is_ok(), "control: and its writer-time check passes");
    test_typed_lane_env(id, None);
    assert!(core.payload_guard(id, 1, "L1".into(), &opener).is_none(), "no late payload is armed");
    assert!(core.payload_guard_check(id, &guard).is_err(), "and none armed earlier is written");
    // The promotion and the upload.
    core.typed_arm(ep.clone());
    assert!(!test_is_typed(&core, id), "no promotion installs");
    assert!(!test_checkpoint_path(sid).exists(), "no typed checkpoint written");
    core.inband_start(ep);
    assert!(!test_upload_present(id), "no upload starts");
    assert!(!core.nesthooks.lock().contains_key(&id), "nothing armed");
    // The session list / orphan scan / adopt / end transport.
    assert!(matches!(core.remote_transport(id), Err(("typed_lane_off", _))), "a typed tab's sessions are not listed");
    assert!(written.lock().is_empty(), "nothing typed: {:?}", String::from_utf8_lossy(&written.lock()));
    // Control: the same transport with the flag set.
    test_typed_lane_env(id, Some("1"));
    assert!(core.remote_transport(id).is_ok(), "control: listed with the flag set");
    PersistFile::test_reset(sid);
}

/// THE GATE at the PTY: a typed runtime's credential read is never
/// answered while the lane is off — not the credential, not even the
/// refusal (nothing beyond v0.1.22 is ever typed into a typed tab). The
/// runtime here was installed with the flag set and the flag then reads
/// unset — the last line in front of the writer holds on its own.
/// Control: with the flag set the read is answered (here: refused — the
/// transport is unproven).
#[test]
fn with_the_typed_lane_unset_a_typed_runtimes_auth_read_gets_nothing() {
    for lane in [None, Some("1")] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (sid, _) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        promote(&core, id);
        let written = capture_writes(&core, id);
        test_typed_lane_env(id, lane);
        holder_at(&core, id, 5, 0, "hauth", ACK);
        let out = String::from_utf8_lossy(&written.lock()).into_owned();
        if lane.is_some() {
            assert!(out.starts_with("PULSE-NOAUTH:"), "control: answered with the flag set: {out:?}");
        } else {
            assert!(out.is_empty(), "nothing typed into the typed tab: {out:?}");
            assert_eq!(core.persist.lock().get(&id).map(|r| r.auth), Some(AuthState::Open), "no decision taken");
        }
        PersistFile::test_reset(sid);
    }
}

/// THE GATE, the returning local prompt: with the lane off a pwsh tab
/// with no persistence status stays exactly the v0.1.22 tab (no status
/// appears); a status an opted-in run left is still cleared.
#[test]
fn with_the_typed_lane_unset_the_local_prompt_adds_no_status() {
    let core = test_core();
    let id = Uuid::new_v4();
    test_typed_lane_env(id, None);
    typed_tab_with(&core, id, "L1", None);
    assert!(status(&core, id).is_none(), "premise: no status");
    core.persist_on_outer_pre(id);
    assert!(status(&core, id).is_none(), "no persistence status appears on a plain tab: {:?}", status(&core, id));
    core.persist_status(id, |s| s.ask_host = "left by an opted-in run".into());
    core.persist_on_outer_pre(id);
    assert!(status(&core, id).is_some_and(|s| s.ask_host.is_empty()), "a left-over status is still cleared");
}

// ───────────────────── B2: an instance change ─────────────────────

/// B2 (Astra 4), typed lane: the record of instance "old" carries a REAL
/// markless splice point (`typed_start`, journal revision 0, before the
/// distinguishable bytes `A-SESSION-TAIL`) and a depth-two token `D2`
/// (a `sudo su` inside the old instance). A reattach finds instance "new":
/// neither may survive the transition — not in the live store (`D2` is no
/// scope), not in the record. Then a new daemon (disk reload) and an idle,
/// COMPLETE, markless reattach of "new" — the same instance now: the old
/// cut must not authorize splicing the tab journal (the tail stays), and
/// `D2` is not registered. R12 kept both: the reload cut A's bytes away
/// and registered A's deeper subtree.
#[test]
fn an_instance_change_drops_the_old_instances_cut_and_deeper_shells_across_reloads() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    let j = core.journal(id).expect("journal");
    let cut = j.lock().absolute_len();
    let _ = j.lock().append(b"A-SESSION-TAIL\r\n");
    assert_eq!(j.lock().revision(), 0, "premise: revision 0");
    PersistFile {
        v: 1,
        hold_id: Some(Uuid::new_v4()),
        secret: "ab".repeat(32),
        session_live: true,
        typed_host: key.clone(),
        typed_token: "T0".into(),
        nested_tokens: vec!["T0".into(), "D2".into()],
        inst: "old".into(),
        typed_start: Some((cut, 0)),
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
    promote(&core, id);
    assert_eq!(core.persist.lock().get(&id).and_then(|r| r.file.typed_start), Some((cut, 0)), "premise: the old cut is the record's");
    holder_at(&core, id, 5, 0, "hattach", &attach_json_full(false, "new", false));
    let disk = PersistFile::load(sid);
    assert_eq!(disk.inst, "new", "premise: the found instance is committed");
    assert_eq!(disk.typed_start, None, "the old instance's splice point leaves the record");
    assert_eq!(disk.nested_tokens, vec!["T0".to_string()], "the candidate at the typed depth stays, nothing deeper");
    assert_eq!(accepted_at(&core, id, "T0"), Some(1), "premise: the candidate is restored at its depth");
    assert_eq!(accepted_at(&core, id, "D2"), None, "the old instance's depth-two shell is no live scope");
    drop(core);
    // A new daemon; an idle, complete, markless reattach of the same holder.
    let core = test_core();
    typed_tab(&core, id, "L2");
    promote(&core, id);
    let j = core.journal(id).expect("journal");
    assert!(String::from_utf8_lossy(&j.lock().tail()).contains("A-SESSION-TAIL"), "premise: the tail is in the journal");
    assert_eq!(j.lock().revision(), 0, "premise: the same journal revision as the old cut's");
    let abs = j.lock().absolute_len();
    holder_at(&core, id, 5, abs, "hattach", &attach_json_full(false, "new", true));
    assert!(String::from_utf8_lossy(&j.lock().tail()).contains("A-SESSION-TAIL"), "the old instance's cut never splices the tab");
    assert_eq!(accepted_at(&core, id, "D2"), None, "nor is its depth-two shell registered after the reload");
    assert_eq!(accepted_at(&core, id, "T0"), Some(1), "control: the found shell's token is");
    PersistFile::test_reset(sid);
}

/// B2 (Astra 4), the Pulse ssh lane: the same transition. The record of
/// instance "old" names the outer shell `AOUT` and a nested `N1`; this
/// daemon's store still has both live. A reattach of "new": `N1` is no
/// scope now (the store's deeper registration is not restored) and the
/// record drops it — so a reload and a second reattach (same instance
/// now) register it neither. Control: `AOUT` is restored.
#[test]
fn a_pulse_lane_instance_change_registers_no_deeper_shell_across_reloads() {
    let id = Uuid::new_v4();
    let seed = |core: &Core| {
        add_ssh_terminal(core, id);
        add_session(core, id, 4);
        add_journal(core, id);
        test_install_held(core, id, 4);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.expect_reattach = true;
            rt.staged = None;
        }
    };
    let core = test_core();
    seed(&core);
    test_edit_file(&core, id, |f| {
        f.inst = "old".into();
        f.outer_token = "AOUT".into();
        f.nested_tokens = vec!["N1".into()];
    });
    core.blocks.lock().entry(id).or_insert_with(blocks::BlockStore::empty).restore_tokens_all("AOUT".into(), vec!["N1".into()], true);
    assert_eq!(accepted_at(&core, id, "N1"), Some(1), "premise: N1 is live in this daemon");
    holder_at(&core, id, 4, 0, "hattach", &attach_json_full(false, "new", false));
    assert_eq!(PersistFile::load(id).inst, "new", "premise: the found instance is recorded");
    assert!(PersistFile::load(id).nested_tokens.is_empty(), "the deeper registration leaves the record");
    assert_eq!(accepted_at(&core, id, "N1"), None, "and is not restored as a live scope");
    drop(core);
    let core = test_core();
    seed(&core);
    test_edit_file(&core, id, |f| *f = PersistFile::load(id));
    holder_at(&core, id, 4, 0, "hattach", &attach_json_full(false, "new", false));
    assert!(matches!(scope(&core, id, "AOUT"), Some(blocks::HookScope::Outer)), "control: the outer token is restored");
    assert_eq!(accepted_at(&core, id, "N1"), None, "the old instance's nested shell is not, after the reload");
    PersistFile::test_reset(id);
}

// ───────────────────── B3: post-settle effects ─────────────────────

/// The history fixture: the live store's retained open `claude` (its key
/// is the CLI block's) and a history scratch in which it ended.
fn history_with_closed_cli(core: &Core, id: Uuid) -> (blocks::BlockStore, (u32, u64)) {
    let mut map = core.blocks.lock();
    let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
    s.on_pre_from(blocks::shell_id("R"), Some(0), 1, "/".into(), 5, 1);
    s.on_prompt_start(5, 1);
    s.open_block_from(blocks::shell_id("R"), "claude".into(), 21, 1);
    let key = s.recs.last().map(|r| (r.epoch, r.start_off)).expect("premise: a record");
    let mut h = s.history_scratch();
    h.on_pre_from(blocks::shell_id("R"), Some(0), 1, "/".into(), 99, 1);
    h.on_prompt_start(99, 1);
    h.open_block_from(blocks::shell_id("R"), "claude".into(), 110, 1);
    h.on_pre_from(blocks::shell_id("R"), Some(3), 2, "/".into(), 150, 1);
    h.on_prompt_start(150, 1);
    (h, key)
}

/// B3 (Astra 5, Neon 2 N12-4a): A's history merge closed the CLI block it
/// carried and removed exactly its key; paused right after, successor B
/// installs its OWN CLI — its key, its visible `inner_cli` and its resume
/// sidecar (its M0 snapshot). A's follow-ons must leave all three: they
/// are versioned by their owner, never applied by id. R12 cleared B's
/// `inner_cli` and deleted B's sidecar. Control: A's own merge clears its
/// CLI and deletes its own sidecar.
#[test]
fn a_late_history_merge_never_erases_a_successors_cli_or_resume_sidecar() {
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        let a = test_epoch(&core, id);
        let (scratch, key) = history_with_closed_cli(&core, id);
        core.cli_blocks.lock().insert(id, key);
        core.state.lock().terminal_mut(id).expect("meta").inner_cli = Some(cli("claude"));
        remote_probe::save_sidecar(id, &sidecar(key)).expect("premise: A's sidecar");
        let (at, go) = testpoint::pause_for("history-merged", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || c2.persist_history_adopt(id, Some(HistoryScratch { epoch: a, store: scratch })));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's merge is done");
        assert!(!core.cli_blocks.lock().contains_key(&id), "premise: A removed its own key");
        let b_key = (key.0, key.1 + 1000);
        if replaced {
            test_install_held(&core, id, 4);
            core.cli_blocks.lock().insert(id, b_key);
            core.state.lock().terminal_mut(id).expect("meta").inner_cli = Some(cli("codex"));
            remote_probe::save_sidecar(id, &sidecar(b_key)).expect("premise: B's sidecar");
        }
        go.send(()).expect("go");
        join_within(job, 10, "A's merge continuation");
        if replaced {
            assert_eq!(inner_cli(&core, id).map(|c| c.adapter), Some("codex".to_string()), "B's visible CLI stays");
            assert_eq!(remote_probe::load_sidecar(id).map(|s| s.block_key), Some(b_key), "B's resume sidecar stays");
            assert_eq!(core.cli_blocks.lock().get(&id).copied(), Some(b_key), "B's key stays");
        } else {
            assert_eq!(inner_cli(&core, id), None, "control: A's CLI is cleared");
            assert!(remote_probe::load_sidecar(id).is_none(), "control: A's sidecar is deleted");
        }
        remote_probe::delete_sidecar(id);
        PersistFile::test_reset(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// B3 (Astra 5): the ordinary close path (`clear_cli_block_on_close`, a
/// hook's dangling or deferred close) runs the same owner-checked
/// follow-ons: its own CLI is cleared and its own sidecar deleted, while a
/// sidecar that already names ANOTHER block (a successor's snapshot) stays.
#[test]
fn the_ordinary_cli_close_deletes_only_its_own_sidecar() {
    for theirs in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let key = (1u32, 21u64);
        core.cli_blocks.lock().insert(id, key);
        core.state.lock().terminal_mut(id).expect("meta").inner_cli = Some(cli("claude"));
        let on_disk = if theirs { (1, 9999) } else { key };
        remote_probe::save_sidecar(id, &sidecar(on_disk)).expect("premise: a sidecar");
        let rec = crate::state::BlockRec {
            epoch: key.0,
            n: 1,
            cmd: "claude".into(),
            cwd: None,
            exit: Some(0),
            started_ms: 0,
            ended_ms: Some(1),
            start_off: key.1,
            end_off: Some(99),
            truncated: false,
            shell: 0,
        };
        core.clear_cli_block_on_close(id, &[rec]);
        assert!(!core.cli_blocks.lock().contains_key(&id) && inner_cli(&core, id).is_none(), "premise: the CLI block ended");
        assert_eq!(remote_probe::load_sidecar(id).is_some(), theirs, "only the closed block's own sidecar is deleted (theirs: {theirs})");
        remote_probe::delete_sidecar(id);
    }
}

/// B3: the sidecar delete judged on its owner and the save of a successor
/// share one guard. Paused after judging A's sidecar its own, a successor's
/// save must wait — so A removes A's, and B's lands after it. Without the
/// guard B's save landed in the window and A's remove deleted B's.
#[test]
fn an_owner_checked_sidecar_delete_never_removes_a_save_made_after_its_judgement() {
    crate::daemon::lockorder_tests::test_data_dir();
    let id = Uuid::new_v4();
    let (a, b) = ((1u32, 21u64), (1u32, 4242u64));
    remote_probe::save_sidecar(id, &sidecar(a)).expect("premise: A's sidecar");
    let (at, go) = testpoint::pause_for("sidecar-delete-judged", id);
    let del = std::thread::spawn(move || remote_probe::delete_sidecar_of(id, a));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's sidecar judged A's");
    let (tx, rx) = std::sync::mpsc::channel();
    // R14: a WITNESS that B's save reached the disputed acquisition (the
    // point right before it) and that the guard is held — so the absence
    // below is the guard's doing, never an unscheduled worker's.
    let reached = testpoint::arm_for("sidecar-guard-wait", id);
    let save = std::thread::spawn(move || {
        let ok = remote_probe::save_sidecar(id, &sidecar(b)).is_ok();
        let _ = tx.send(());
        ok
    });
    reached.recv_timeout(Duration::from_secs(10)).expect("witness: B's save reached the sidecar guard");
    assert!(remote_probe::test_sidecar_guard_held(id), "witness: the guard is held (by the paused delete)");
    assert!(rx.try_recv().is_err(), "B's save waits for the judged delete");
    go.send(()).expect("go");
    assert!(join_within(del, 10, "A's delete"), "A's own sidecar is deleted");
    assert!(join_within(save, 10, "B's save"), "B's sidecar is saved");
    assert_eq!(remote_probe::load_sidecar(id).map(|s| s.block_key), Some(b), "B's sidecar survives");
    remote_probe::delete_sidecar(id);
}

/// B3 (Astra 5, the splice tail): A's reattach splice is paused AFTER its
/// final comparison (the publication is judged A's own). Successor B's
/// installation must wait for A's publication — B is installed, and writes
/// its preface, after it: B's preface is never replaced by A's. R12 judged
/// under a temporary `persist` guard and published after releasing it: B
/// could install and write its preface in between and lose it to A's.
#[test]
fn a_successor_is_never_installed_between_a_splices_judgement_and_publication() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    let j = add_journal(&core, id);
    let _ = j.lock().append(b"A's session output, then the dead link's tail\r\n");
    test_install_held(&core, id, 3);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
        rt.file.inst = "i1".into();
    }
    let a = test_epoch(&core, id);
    let _rx = subscribed_client(&core, id);
    let abs = j.lock().absolute_len();
    let (at, go) = testpoint::pause_for("splice-publish-judged", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json_full(false, "i1", false)));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's publication is judged A's own");
    let (tx, rx) = std::sync::mpsc::channel();
    let c3 = core.clone();
    // R14: a WITNESS that B's installation reached the ownership
    // acquisition and that the owner is held (see the sidecar test).
    let reached = testpoint::arm_for("rt-owner-contended", id);
    let successor = std::thread::spawn(move || {
        test_install_held(&c3, id, 3);
        if let Some(s) = c3.sessions.lock().get(&id) {
            s.preface.lock().push_info_line("B's preface");
        }
        let _ = tx.send(());
    });
    reached.recv_timeout(Duration::from_secs(10)).expect("witness: B's installation reached the runtime ownership");
    assert!(test_rt_owner_held(id), "witness: the owner is held (by A's paused splice)");
    assert!(rx.try_recv().is_err(), "B's installation waits for A's publication");
    assert_eq!(test_epoch(&core, id), a, "premise: still A's runtime");
    go.send(()).expect("go");
    join_within(job, 10, "A's splice");
    join_within(successor, 10, "B's installation");
    assert_ne!(test_epoch(&core, id), a, "premise: B took the terminal");
    let preface = core.sessions.lock().get(&id).map(|s| s.preface.lock().bytes.clone()).unwrap_or_default();
    assert!(String::from_utf8_lossy(&preface).contains("B's preface"), "B's preface is not replaced by A's");
    PersistFile::test_reset(id);
}

/// B3 (Astra 5, the outer-pre append): a daemon-authored append for typed
/// runtime A paused after its judgement — successor B's installation waits
/// for the append (one ownership boundary).
#[test]
fn a_successor_is_never_installed_between_an_appends_judgement_and_the_append() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    let a = promote(&core, id);
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("session");
    core.ingest(id, &term, &mut crate::daemon::ImmediateProcessor::new(), b"\x1b[?1049hA's full-screen program", false);
    let (at, go) = testpoint::pause_for("append-for-judged", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.typed_leave_dead_screen(id, a));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's append is judged A's own");
    let (tx, rx) = std::sync::mpsc::channel();
    let c3 = core.clone();
    let reached = testpoint::arm_for("rt-owner-contended", id);
    let successor = std::thread::spawn(move || {
        test_install_held(&c3, id, 5);
        let _ = tx.send(());
    });
    reached.recv_timeout(Duration::from_secs(10)).expect("witness: B's installation reached the runtime ownership");
    assert!(test_rt_owner_held(id), "witness: the owner is held (by A's paused append)");
    assert!(rx.try_recv().is_err(), "B's installation waits for A's append");
    go.send(()).expect("go");
    join_within(job, 10, "A's append");
    join_within(successor, 10, "B's installation");
    assert_ne!(test_epoch(&core, id), a, "premise: B took the terminal afterwards");
    PersistFile::test_reset(sid);
}

// ───────────────────── B4: a late remote end ─────────────────────

/// B4 (Astra 6): the end of remote incarnation S1 was decided for holder
/// instance "i1" (before the kill). Paused after its decision was loaded,
/// a REPLACEMENT holder runs under the SAME remote id — instance "i2" —
/// as a live runtime ("live") or as the record on disk with no runtime
/// ("disk"). The late end must retire neither. R12 compared the remote id
/// alone on the live branch: the replacement lost its checkpoint and was
/// treated as deliberately ended. Control: no replacement — ended.
#[test]
fn a_late_remote_end_never_retires_a_new_instance_under_the_same_id() {
    for leg in ["live", "disk", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        let s1 = Uuid::new_v4();
        let file = |inst: &str| PersistFile { v: 1, hold_id: Some(s1), session_live: true, inst: inst.into(), secret: "ab".repeat(32), ..Default::default() };
        file("i1").save(id);
        if leg != "disk" {
            test_install_held(&core, id, 4);
            test_edit_file(&core, id, |f| *f = file("i1"));
        }
        let ended = core.remote_end_identities(s1);
        assert_eq!(ended.len(), 1, "premise: one record names S1");
        assert_eq!(ended[0].inst, "i1", "premise: the end is decided for instance i1");
        let (at, go) = testpoint::pause_for("remote-end-loaded", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || c2.persist_remote_ended(s1, &ended));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the end reached its decision");
        match leg {
            "live" => {
                test_install_held(&core, id, 4);
                test_edit_file(&core, id, |f| *f = file("i2"));
                if let Some(rt) = core.persist.lock().get_mut(&id) {
                    rt.inst = "i2".into();
                }
            }
            "disk" => file("i2").save_checked(id).expect("premise: the replacement is recorded"),
            _ => {}
        }
        go.send(()).expect("go");
        join_within(job, 10, "the remote end");
        match leg {
            "live" => {
                let (hexit, live, inst) = core.persist.lock().get(&id).map(|r| (r.hexit, r.file.session_live, r.file.inst.clone())).expect("runtime");
                assert_eq!((hexit, live, inst.as_str()), (None, true, "i2"), "the replacement runtime is not ended");
            }
            "disk" => {
                let disk = PersistFile::load(id);
                assert_eq!((disk.session_live, disk.inst.as_str()), (true, "i2"), "the replacement's record is not ended: {disk:?}");
            }
            _ => {
                let hexit = core.persist.lock().get(&id).and_then(|r| r.hexit);
                assert_eq!(hexit, Some(0), "control: the instance the end was for is ended");
            }
        }
        PersistFile::test_reset(id);
    }
}

// ───────────────────── B5: the direct-save order ─────────────────────

/// B5 (Neon 2 N12-4b): a NEW incarnation's direct checkpoint save
/// (`save_checked`, the launch plan's) took its decision first; paused
/// before its file's commit guard, a remote end of the OLD incarnation
/// (no runtime: the on-disk read-compare-write, its sequence minted later)
/// commits first. The plan's save must still land — the new incarnation's
/// secret on disk. R12 ordered the direct save by its early sequence: a
/// silent `Ok` that wrote nothing.
#[test]
fn a_direct_checkpoint_save_is_never_dropped_behind_a_remote_end() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let (s1, s2) = (Uuid::new_v4(), Uuid::new_v4());
    PersistFile { v: 1, hold_id: Some(s1), session_live: true, inst: "i1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
    let ended = core.remote_end_identities(s1);
    let (at, go) = testpoint::pause_for("save-checked-decided", id);
    let plan = std::thread::spawn(move || {
        PersistFile { v: 1, hold_id: Some(s2), session_live: true, secret: "cd".repeat(32), ..Default::default() }.save_checked(id).is_ok()
    });
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the plan's save decided");
    core.persist_remote_ended(s1, &ended);
    assert!(!PersistFile::load(id).session_live, "premise: the end committed first");
    go.send(()).expect("go");
    assert!(join_within(plan, 10, "the plan's save"), "the save reports success");
    let disk = PersistFile::load(id);
    assert_eq!((disk.hold_id, disk.session_live, disk.secret.as_str()), (Some(s2), true, "cd".repeat(32).as_str()), "the new incarnation is on disk: {disk:?}");
    PersistFile::test_reset(id);
}

/// B5 control: a direct save DECIDED before a delete still never writes
/// the deleted checkpoint back (the order moved into the guard; the
/// tombstone is still judged against the decision).
#[test]
fn a_direct_save_decided_before_a_delete_never_resurrects_it() {
    crate::daemon::lockorder_tests::test_data_dir();
    let id = Uuid::new_v4();
    PersistFile { v: 1, secret: "ab".repeat(32), ..Default::default() }.save(id);
    let (at, go) = testpoint::pause_for("save-checked-decided", id);
    let job = std::thread::spawn(move || PersistFile { v: 1, secret: "cd".repeat(32), ..Default::default() }.save_checked(id).is_ok());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: decided");
    PersistFile::delete(id);
    go.send(()).expect("go");
    assert!(!join_within(job, 10, "the save"), "not a success");
    assert!(!test_checkpoint_path(id).exists(), "the deleted checkpoint is not written back");
}

// ───────────────────── B6: notices ─────────────────────

/// B6, pure: a status's reason is replaced without erasing what was said
/// about dropped typing; a specific reason is recognised.
#[test]
fn a_reason_never_erases_the_undelivered_keystrokes_notice() {
    let und = super::super::nesthook::with_undelivered("", 3);
    assert_eq!(note_with_reason(&und, "attached elsewhere (x)"), format!("attached elsewhere (x) · {und}"));
    assert_eq!(note_with_reason(&format!("old · {und}"), ""), und);
    assert_eq!(note_with_reason("old", "new"), "new");
    assert_eq!(note_reason(&format!("old · {und}")), "old");
    assert!(reason_is_specific(UNIDENTIFIED_SSH_NOTE) && reason_is_specific(AUTH_WITHHELD_NOTE) && reason_is_specific("server: x"));
    assert!(!reason_is_specific("not persistent this time: the session holder did not attach"));
}

/// B6 (Astra 11), Pulse ssh lane, production paths: the tab says that
/// typing was dropped, and that the server explained something; then the
/// fresh shell speaks with no holder (the GENERIC fallback note). The
/// specific reason stays — one account per episode — and so does the
/// undelivered notice. Then another device takes the session (a new
/// reason): the undelivered notice still stays. R12 replaced the whole
/// line each time.
#[test]
fn a_later_status_never_overwrites_a_specific_reason_or_the_undelivered_notice() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    test_install_held(&core, id, 4);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
        // A host of its own (the fallback forgets the host's delivery).
        rt.args = vec![format!("u@{id}")];
        rt.staged = Some(Staged { rotation: Some(("ROT1".into(), 0)), f2: None, notices: Vec::new() });
    }
    let und = super::super::nesthook::with_undelivered("", 2);
    holder_at(&core, id, 4, 0, "hnote", r#"{"kind":"note","text":"maintenance at 5"}"#);
    core.persist_status(id, |s| s.note = super::super::nesthook::with_undelivered(&s.note, 2));
    assert_eq!(note(&core, id), format!("server: maintenance at 5 · {und}"), "premise: both are said");
    core.persist_before_hook(id, "ROT1");
    assert!(core.persist.lock().get(&id).is_some_and(|r| r.staged.is_none()), "premise: the fallback settled");
    assert_eq!(note(&core, id), format!("server: maintenance at 5 · {und}"), "the generic fallback never replaces the specific reason");
    holder_at(&core, id, 4, 0, "hkick", r#"{"by":"laptop"}"#);
    assert!(note(&core, id).starts_with("attached elsewhere (laptop)"), "premise: a new reason: {}", note(&core, id));
    assert!(note(&core, id).ends_with(&und), "the undelivered notice stays: {}", note(&core, id));
    PersistFile::test_reset(id);
}
