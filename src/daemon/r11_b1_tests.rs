//! Round 11, section B1: typed identity, promotion, the auth credential
//! (daemon side), the settled-attach continuation and status —
//! production-path tests. Interleavings are forced with testpoints (never a
//! sleep); every premise is asserted; each test fails when the fix it pins
//! is reverted (the mutations are recorded in `scratchpad/r11-b1.md`).
//!
//! A child of `persist` (registered there), like `r10_b_tests`.

use super::*;
use crate::daemon::lockorder_tests::{
    add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, require_embedded_holders, test_core,
};
use crate::daemon::{blocks, reconnect, session, testpoint, Core};

// ───────────────────────────── fixtures ─────────────────────────────

/// A pwsh tab (spawn 5) whose typed ssh is in front: its depth-1 login
/// shell carries `login`, the tab's own shell `OUT`; persistence allowed
/// for the host. Returns (typed session id, host key).
fn typed_tab(core: &Arc<Core>, id: Uuid, login: &str) -> (Uuid, String) {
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
    consent_set(&key, true);
    (typed_session_id(id, &key), key)
}

/// The production promotion of the episode in front: its runtime's epoch.
fn promote(core: &Arc<Core>, id: Uuid) -> u64 {
    let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
    core.typed_arm(ep);
    core.persist.lock().get(&id).filter(|r| r.typed.is_some()).map(|r| r.epoch).expect("premise: promoted")
}

fn created_token(core: &Core, id: Uuid) -> String {
    core.persist.lock().get(&id).map(|r| r.typed_new_token.clone()).unwrap_or_default()
}

fn holder_at(core: &Core, id: Uuid, gen: u64, abs: u64, verb: &str, json: &str) {
    let token = test_htok(core, id);
    core.on_holder_event(id, gen, HolderAt { abs, alt: false }, &blocks::BlockEvent {
        token,
        verb: blocks::HookVerb::Holder { verb: verb.into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

fn attach_json(created: bool, inst: &str) -> String {
    format!(
        r#"{{"v":2,"created":{created},"pid":1,"inst":"{inst}","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":false}}"#
    )
}

fn hattach(core: &Core, id: Uuid, created: bool, inst: &str) {
    holder_at(core, id, 5, 0, "hattach", &attach_json(created, inst));
}

fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
    core.on_block_event(id, 5, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn pre_verb(exit: i64, n: u32, cwd: &str) -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(exit), n, cwd: cwd.into(), native: None }
}

fn init_verb() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() }
}

fn accepted_at(core: &Core, id: Uuid, token: &str) -> Option<usize> {
    match core.blocks.lock().get(&id).and_then(|s| s.scope_of(token)) {
        Some(blocks::HookScope::Nested { depth }) => Some(depth),
        _ => None,
    }
}

/// A live typed record: the recorded shell `T0` (verified, with
/// completion state) of holder instance "old".
fn live_record(id: Uuid, sid: Uuid, key: &str, pending: &str) {
    PersistFile {
        v: 1,
        hold_id: Some(Uuid::new_v4()),
        secret: "ab".repeat(32),
        session_live: true,
        typed_host: key.to_string(),
        typed_token: "T0".into(),
        nested_tokens: vec!["T0".into()],
        verified_tokens: vec!["T0".into()],
        hooks_verified: true,
        comp_shells: vec![(1, "bash".into(), true)],
        inst: "old".into(),
        pending_token: pending.to_string(),
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
}

// ───────────────────── B1-1: the unresolved candidate ─────────────────────

/// B1-1 (Astra 1, Neon 2 N10-1, Neon 1 R10-2): a live typed record whose
/// session was replaced unseen (an earlier promotion's attach created
/// holder "new", running creation token C1, and the link died before its
/// `hattach`). The next reattach finds "new": the record must keep BOTH
/// candidates, and the instance they belong to, until the found shell's
/// own hook settles it — across an idle mark becoming durable, a reload of
/// everything from disk exactly between that `hattach` and the candidate's
/// first hook, and a SECOND idle reattach. R10 stamped the found instance
/// (attach and idle mark alike), so the second reattach saw "same
/// instance", dropped C1 and erased it from the disk: every hook of the
/// live shell rejected for good. Across the instance change the old
/// instance's verification and completion state are not restored; the
/// adoption leaves nothing of the old instance in the record.
#[test]
fn an_unseen_replacement_survives_a_reload_before_its_first_hook_and_a_second_idle_reattach() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    live_record(id, sid, &key, "");
    // Promotion #1: its creation token is recorded beside the live one; its
    // attach created "new" unseen — Pulse dies before the `hattach`.
    promote(&core, id);
    let c1 = created_token(&core, id);
    assert_eq!(PersistFile::load(sid).pending_token, c1, "premise: the creation token is on disk");
    drop(core);
    // Promotion #2 (a new daemon) reuses C1; its reattach finds "new".
    let core = test_core();
    typed_tab(&core, id, "L2");
    promote(&core, id);
    assert_eq!(created_token(&core, id), c1, "premise: the recorded creation token is reused");
    hattach(&core, id, false, "new");
    assert_eq!(test_attached(&core, id), Some(false), "premise: a reattach");
    assert!(
        !core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(1)),
        "across an instance change the old instance's verification is not credited to the found shell"
    );
    assert!(core.comp_snapshot(id).is_empty(), "nor its completion state");
    // The found session is idle: no hook, but a quiet mark of "new" becomes
    // durable — a checkpoint is taken.
    core.persist_end_replay(id, test_epoch(&core, id), "complete");
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.last_mark = Some(MarkRec { inst: "new".into(), m: 1, off: 7, alt: false });
    }
    let (live, ver) = core.persist_live_shells_gen(id).expect("premise: a live held runtime");
    if let Some(j) = core.persist_on_durable(id, 7, Some((live, ver))) {
        let _ = core.persist_run(j);
    }
    let disk = PersistFile::load(sid);
    assert_eq!(
        (disk.inst.as_str(), disk.pending_inst.as_str(), disk.pending_token.as_str()),
        ("old", "new", c1.as_str()),
        "the record names the recorded instance, the found one beside it, and the candidate"
    );
    // CRASH exactly between the `hattach` and the candidate's first hook.
    drop(core);
    // Reattach #2 — idle again — from a new daemon.
    let core = test_core();
    typed_tab(&core, id, "L3");
    promote(&core, id);
    assert_eq!(created_token(&core, id), c1, "the candidate is still the recorded creation token");
    hattach(&core, id, false, "new");
    assert_eq!(PersistFile::load(sid).pending_token, c1, "a second reattach of the same found holder keeps the candidate on disk");
    // The live shell's first hook: adopted, recorded, the old instance gone
    // — in the adoption's own save, before any later sync rewrites the
    // shells (a crash right after it must not leave the old instance's
    // state beside the new token).
    let (at, go) = testpoint::pause_for("candidate-adopted", id);
    let c2 = core.clone();
    let c1b = c1.clone();
    let job = std::thread::spawn(move || hook(&c2, id, &c1b, pre_verb(0, 4, "/home/u")));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the candidate was adopted");
    let disk = PersistFile::load(sid);
    go.send(()).expect("go");
    join_within(job, 10, "the candidate's hook");
    assert_eq!(accepted_at(&core, id, &c1), Some(1), "the live shell's hooks are accepted at its depth");
    assert_eq!(disk.typed_token, c1, "recorded as the session's own");
    assert_eq!((disk.pending_token.as_str(), disk.inst.as_str(), disk.pending_inst.as_str()), ("", "new", ""), "settled on the found instance");
    assert!(!disk.verified_tokens.contains(&"T0".to_string()) && disk.comp_shells.is_empty(), "nothing of the old instance's shells: {disk:?}");
    assert!(!disk.nested_tokens.contains(&"T0".to_string()), "not its subtree either: {:?}", disk.nested_tokens);
    PersistFile::test_reset(sid);
}

/// B1-1: the RECORDED token spoke while the candidate was unresolved —
/// the found holder runs the recorded session after all (its record named
/// a stale instance): the candidate is dropped and the found instance
/// committed. Control: until then both are on disk.
#[test]
fn the_recorded_shells_own_hook_settles_an_unresolved_instance() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    live_record(id, sid, &key, "C1");
    promote(&core, id);
    assert_eq!(created_token(&core, id), "C1", "premise: a recorded creation token");
    hattach(&core, id, false, "new");
    assert_eq!(PersistFile::load(sid).pending_token, "C1", "premise: unresolved");
    hook(&core, id, "T0", pre_verb(0, 2, "/home/u"));
    assert_eq!(accepted_at(&core, id, "T0"), Some(1), "the recorded shell keeps its token");
    let disk = PersistFile::load(sid);
    assert_eq!((disk.pending_token.as_str(), disk.inst.as_str(), disk.pending_inst.as_str()), ("", "new", ""), "settled: {disk:?}");
    hook(&core, id, "C1", pre_verb(0, 3, "/home/u"));
    assert_eq!(accepted_at(&core, id, "C1"), None, "the dropped candidate is no longer accepted");
    PersistFile::test_reset(sid);
}

/// B1-1: a found instance that is not the recorded one, when no creation
/// token was READ from the record (this promotion minted its own — no
/// earlier creation can have run it): there is no candidate to keep — the
/// found instance is committed at once (R10 kept the fresh token as a
/// candidate). Its shells are still verified only by their own hooks.
#[test]
fn a_found_instance_with_no_recorded_creation_is_committed_at_once() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    live_record(id, sid, &key, "");
    promote(&core, id);
    let fresh = created_token(&core, id);
    hattach(&core, id, false, "new");
    let disk = PersistFile::load(sid);
    assert_eq!((disk.inst.as_str(), disk.pending_inst.as_str(), disk.pending_token.as_str()), ("new", "", ""), "no candidate: {disk:?}");
    assert!(core.persist.lock().get(&id).is_some_and(|r| r.typed_alt.is_empty()), "the minted token {fresh} is no alternative");
    PersistFile::test_reset(sid);
}
// ───────────────────── B1-6: one token per shell incarnation ─────────────────────

/// B1-6 (Astra 11): the refused holder's fallback shell ran the
/// promotion's rc with creation token C — that shell IS an incarnation of
/// its own. The next genuine creation must run another token (R10 reused
/// the recorded C: two real shells shared `(shell_id, counter)`, and D's
/// history could close or drop one's command for the other's). Legs: an
/// unsettled new incarnation (abandoned: a new id too), and a live record
/// (C forgotten as its creation candidate). A third leg pins the retired
/// list itself: a record still naming C as its candidate never hands it out.
#[test]
fn a_fallback_shells_creation_token_is_never_run_by_another_shell() {
    for leg in ["new", "live", "retired-listed"] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, key) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        if leg != "new" {
            live_record(id, sid, &key, "");
        }
        let (c, hold1) = if leg == "retired-listed" {
            let mut f = PersistFile::load(sid);
            f.pending_token = "CRET".into();
            f.retired_tokens = vec!["CRET".into()];
            f.save(sid);
            ("CRET".to_string(), f.hold_id)
        } else {
            promote(&core, id);
            let c = created_token(&core, id);
            let hold1 = PersistFile::load(sid).hold_id;
            // The holder refused: no `hattach`; the fallback shell's init.
            hook(&core, id, &c, init_verb());
            assert!(core.persist.lock().get(&id).is_none(), "({leg}) premise: the promotion fell back");
            let disk = PersistFile::load(sid);
            assert!(disk.retired_tokens.contains(&c), "({leg}) the fallback's token is retired on disk: {disk:?}");
            assert_ne!(disk.pending_token, c, "({leg}) and no longer a creation candidate");
            (c, hold1)
        };
        // A later episode: a new login shell, a genuine promotion.
        hooked_bash_clear(id);
        core.blocks.lock().get_mut(&id).expect("store").restore_tokens_all("OUT".into(), vec!["L2".into()], true);
        promote(&core, id);
        let c2 = created_token(&core, id);
        assert_ne!(c2, c, "({leg}) the next creation runs a token of its own");
        let disk = PersistFile::load(sid);
        assert_eq!(disk.pending_token, c2, "({leg}) recorded before it is typed");
        if leg == "new" {
            assert_ne!(disk.hold_id, hold1, "the abandoned unsettled incarnation is not reused");
        } else {
            assert_eq!(disk.hold_id, hold1, "({leg}) the live session stays the one attached");
        }
        PersistFile::test_reset(sid);
    }
}

// ───────────────────── B1-2: one promotion owns the checkpoint ─────────────────────

/// B1-2 (Astra 2): two promotions of the same episode race (a consent
/// answer and a hook-driven promotion, or a delivery completing). The
/// first is paused right after it READ the checkpoint; the second runs
/// meanwhile. Only one may own the record: the second must not touch the
/// sidecar at all (R10: both read the empty checkpoint, both minted and
/// saved a remote id, secret and token; the runtime winner typed its own
/// while the loser's record stayed on disk). After both, the record on
/// disk is exactly the installed runtime's.
#[test]
fn two_concurrent_promotions_leave_one_owner_of_the_checkpoint() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    let ep = core.typed_episode(id, 1).expect("premise: the episode is in front");
    let (at, go) = testpoint::pause_for("typed-arm-loaded", id);
    let c2 = core.clone();
    let ep_a = ep.clone();
    let first = std::thread::spawn(move || c2.typed_arm(ep_a));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the first promotion read the checkpoint");
    core.typed_arm(ep);
    assert!(!test_checkpoint_path(sid).exists(), "the second promotion never wrote the checkpoint the first one owns");
    assert!(core.persist.lock().get(&id).is_none(), "nor installed a runtime of its own");
    go.send(()).expect("go");
    join_within(first, 10, "the first promotion");
    let disk = PersistFile::load(sid);
    let (hold, token) = core.persist.lock().get(&id).map(|r| (r.file.hold_id, r.typed_new_token.clone())).expect("premise: promoted once");
    assert_eq!((disk.hold_id, disk.pending_token.clone()), (hold, token), "the record on disk is the installed runtime's");
    PersistFile::test_reset(sid);
}

/// B1-2 (Astra 2, second half): a promotion whose checkpoint cannot be
/// rewritten. Attach-only recovery is told apart from permission to create:
/// a recorded creation token goes ahead as planned (it is on disk); a LIVE
/// record whose creation token was only minted now reattaches ONLY — the
/// live shell's own token, no `--create` (R10 went ahead with creation
/// under that token: a new shell with a dead incarnation's identity); a new
/// session that cannot be recorded is not made.
#[test]
fn a_failed_save_never_creates_under_a_token_no_disk_names() {
    for leg in ["live, creation token recorded", "live, creation token minted now", "new"] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, key) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        match leg {
            "new" => {}
            "live, creation token recorded" => live_record(id, sid, &key, "C1"),
            _ => live_record(id, sid, &key, ""),
        }
        let path = test_checkpoint_path(sid);
        crate::daemon::privfile::test_fail_writes(&path, true);
        let ep = core.typed_episode(id, 1).expect("premise: the episode is in front");
        core.typed_arm(ep);
        crate::daemon::privfile::test_fail_writes(&path, false);
        let rt = core.persist.lock().get(&id).map(|r| (r.typed_new_token.clone(), r.typed_attach_only));
        // R12 (B1-1): the attach-only rc carries a throwaway token minted
        // now — never the live shell's own `T0` (R11).
        let rt = rt.map(|(t, a)| (if leg == "live, creation token minted now" && t != "T0" && !t.is_empty() { "fresh".to_string() } else { t }, a));
        let want = match leg {
            "live, creation token recorded" => Some(("C1".to_string(), false)),
            "live, creation token minted now" => Some(("fresh".to_string(), true)),
            _ => None,
        };
        assert_eq!(rt, want, "{leg}");
        PersistFile::test_reset(sid);
    }
}
// ───────────────────── B1-3: the credential ─────────────────────

/// Every PTY write call, separately.
type WriteCalls = Arc<Mutex<Vec<Vec<u8>>>>;

/// A writer that records every write call separately.
struct Calls(WriteCalls);
impl std::io::Write for Calls {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().push(b.to_vec());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A Pulse ssh terminal whose held runtime (spawn 4) asks for its
/// credential; every PTY write call recorded.
fn auth_terminal() -> (Arc<Core>, Uuid, WriteCalls) {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    test_install_held(&core, id, 4);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(Mutex::new(Box::new(Calls(calls.clone()))));
    }
    (core, id, calls)
}

const ASK: &str = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;
const CLOSED: &str = r#"{"closed":1,"ack":1}"#;

fn auth_state(core: &Core, id: Uuid) -> Option<AuthState> {
    core.persist.lock().get(&id).map(|r| r.auth)
}

/// B1-3 (Astra 3, agreed with A3): the credential and the refusal are ONE
/// decision per read. A fresh `ack` ask is answered with the inert line and
/// its second kill in ONE write; the reader's close notice afterwards gets
/// nothing (the credential is ahead of it on the stream). A close notice
/// of a read still open gets the refusal line — the reader's only cue to
/// fall back — and the credential is never typed for that read afterwards.
#[test]
fn the_credential_and_the_refusal_are_one_decision_per_read() {
    let nonce = "0123456789abcdef";
    // Answered first.
    let (core, id, calls) = auth_terminal();
    holder_at(&core, id, 4, 0, "hauth", ASK);
    let w = calls.lock().clone();
    assert_eq!(w.len(), 1, "ONE write for the line and its kills: {w:?}");
    assert!(w[0].starts_with(pulse_hold::verbs::SECRET_PREFIX.as_bytes()) && w[0].ends_with(pulse_hold::verbs::SECRET_INERT_TRAILER), "the inert line and its second kill: {:?}", String::from_utf8_lossy(&w[0]));
    assert!(!w[0].contains(&b'\r') && !w[0].contains(&b'\n'), "never submitted");
    assert_eq!(auth_state(&core, id), Some(AuthState::Answered));
    holder_at(&core, id, 4, 0, "hauth", CLOSED);
    assert_eq!(calls.lock().len(), 1, "a close notice behind the credential gets nothing");
    PersistFile::test_reset(id);
    // Closed first.
    let (core, id, calls) = auth_terminal();
    holder_at(&core, id, 4, 0, "hauth", CLOSED);
    let w = calls.lock().clone();
    assert_eq!(w, vec![format!("PULSE-NOAUTH:{nonce}\x15").into_bytes()], "the refusal line for exactly this read, in one write");
    assert_eq!(auth_state(&core, id), Some(AuthState::Refused));
    holder_at(&core, id, 4, 0, "hauth", ASK);
    holder_at(&core, id, 4, 0, "hauth", CLOSED);
    assert_eq!(calls.lock().len(), 1, "a refused read never gets the credential (nor a second refusal)");
    PersistFile::test_reset(id);
}

/// B1-3: a legacy reader (`{}` from R9, R10's `inert` form) gets nothing —
/// not the CR line, not the inert line: it would exec its fallback shell on
/// its own clock. Its close notice (it has none) — nothing either.
#[test]
fn a_reader_that_does_not_wait_for_pulse_fails_closed() {
    for json in ["{}", r#"{"inert":1,"wait_ms":20000}"#, r#"{"closed":1}"#] {
        let (core, id, calls) = auth_terminal();
        holder_at(&core, id, 4, 0, "hauth", json);
        assert!(calls.lock().is_empty(), "{json}: nothing typed");
        assert_eq!(auth_state(&core, id), Some(AuthState::Open), "{json}");
        PersistFile::test_reset(id);
    }
}

/// B1-3: the ask and the close notice race for the writer (the answer is
/// paused holding it, the notice waits behind it): exactly ONE of the
/// credential and the refusal is ever typed, decided under the writer.
#[test]
fn a_racing_close_notice_never_adds_a_refusal_to_a_credential() {
    let (core, id, calls) = auth_terminal();
    let (at, go) = testpoint::pause_for("auth-writer", id);
    let c2 = core.clone();
    let asker = std::thread::spawn(move || holder_at(&c2, id, 4, 0, "hauth", ASK));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the answer holds the writer");
    let c3 = core.clone();
    let closer = std::thread::spawn(move || holder_at(&c3, id, 4, 0, "hauth", CLOSED));
    go.send(()).expect("go");
    join_within(asker, 10, "the ask");
    join_within(closer, 10, "the close notice");
    let w = calls.lock().clone();
    assert_eq!(w.len(), 1, "one decision: {:?}", w.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect::<Vec<_>>());
    assert!(w[0].starts_with(pulse_hold::verbs::SECRET_PREFIX.as_bytes()), "the ask that took the writer first decided it");
    PersistFile::test_reset(id);
}

// ───────────────────── B1-4: a settled attach acts only for its runtime ─────────────────────

/// What a successor runtime owns that a late continuation could touch.
#[derive(Debug, PartialEq)]
struct Owned {
    journal: Vec<u8>,
    len: u64,
    tokens: (String, Vec<String>),
    status: Option<crate::state::PersistStatus>,
    chain: Option<String>,
    comp: Vec<(usize, String, bool)>,
    nested_open: bool,
    cli_block: Option<(u32, u64)>,
    epoch: Option<u64>,
}

fn owned(core: &Core, id: Uuid) -> Owned {
    let j = core.journal(id).expect("journal");
    let (journal, len) = {
        let g = j.lock();
        (g.tail(), g.absolute_len())
    };
    Owned {
        journal,
        len,
        tokens: core.blocks.lock().get(&id).map(|s| s.tokens()).unwrap_or_default(),
        status: core.state.lock().terminal(id).and_then(|t| t.persist.clone()),
        chain: core.reestablish.lock().get(&id).map(|e| format!("{e:?}")),
        comp: core.comp_snapshot(id),
        nested_open: core.nested_open.lock().contains(&id),
        cli_block: core.cli_blocks.lock().get(&id).copied(),
        epoch: core.persist.lock().get(&id).map(|r| r.epoch),
    }
}

/// B1-4 (Astra 5, Neon 1 R10-5): spawn A's holder attach settles A's
/// runtime, and is paused right there ("attach-settled"); the link dies and
/// successor B (spawn 4, its own runtime) is installed and runs: its
/// journal bytes, its shells' tokens, its status and its queued automation
/// (a chain re-establish) are what B made them. A's continuation then
/// resumes. Nothing of B may change — not by the reattach leg (journal
/// splice with A's offsets, token/completion/marker restore, status) nor
/// by the creation leg (A's staged rotation, chain and notices, status).
/// R10 checked A's runtime once, before the pause, and acted by id.
#[test]
fn a_paused_late_attach_leaves_its_successor_exactly_as_it_was() {
    for (created, rotation) in [(false, false), (true, true), (true, false)] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let j = add_journal(&core, id);
        let _ = j.lock().append(b"A's session output\r\n");
        test_install_held(&core, id, 3);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.file.inst = "i1".into();
            rt.file.outer_token = "AOUT".into();
            rt.file.verified_tokens = vec!["AOUT".into()];
            rt.file.comp_shells = vec![(0, "bash".into(), true)];
            rt.file.nested_open = true;
            rt.file.cli_block = Some((1, 2));
            if created {
                rt.staged = Some(Staged { rotation: rotation.then(|| ("AROT".into(), 0)), f2: Some((vec!["A-step".into()], None)), notices: vec!["A-notice".into()] });
            }
        }
        let abs = j.lock().absolute_len();
        let (at, go) = testpoint::pause_for("attach-settled", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json(created, "i1")));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's attach settled its own runtime");
        // Successor B: spawn 4 with its own runtime, output, shells, status
        // and queued chain.
        add_session(&core, id, 4);
        test_install_held(&core, id, 4);
        let _ = j.lock().append(b"B's own output after the relaunch\r\n");
        core.blocks.lock().entry(id).or_insert_with(blocks::BlockStore::empty).restore_tokens_all("BOUT".into(), vec!["BIN".into()], true);
        core.persist_status(id, |s| {
            s.held = false;
            s.note = "B's note".into();
        });
        if let Some(e) = crate::daemon::reestablish::reestablish_entry(id, vec!["B-step".into()], None, 4) {
            core.reestablish.lock().insert(id, e);
        }
        let before = owned(&core, id);
        assert!(before.chain.as_deref().is_some_and(|c| c.contains("B-step")), "premise: B's chain is queued");
        go.send(()).expect("go");
        join_within(job, 10, "A's attach continuation");
        let after = owned(&core, id);
        assert_eq!(after, before, "created={created} rotation={rotation}: A's late continuation changed nothing of B");
        let preface = core.sessions.lock().get(&id).map(|s| String::from_utf8_lossy(&s.preface.lock().bytes).into_owned()).unwrap_or_default();
        assert!(!preface.contains("A-notice"), "created={created}: no notice of A's launch in B's preface: {preface}");
        PersistFile::test_reset(id);
    }
}

/// B1-4 (the history merge): a markless reattach's history scratch joins
/// the live store only while the held runtime it was recorded for is still
/// the terminal's — judged in the merge's own hold. A block epoch spans the
/// tab's typed episodes and a held reattach: R10's block-epoch check alone
/// merged an old runtime's past into its successor's store. Control: its
/// own runtime's merge rebuilds the record.
#[test]
fn a_late_history_merge_never_joins_a_successors_store() {
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        let a = test_epoch(&core, id);
        let store = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            s.rotate("OUT".into());
            let mut h = s.history_scratch();
            h.open_block_from(blocks::shell_id("OUT"), "make".into(), 10, 1);
            h.on_pre_from(blocks::shell_id("OUT"), Some(0), 2, "/".into(), 20, 2);
            h
        };
        if replaced {
            test_install_held(&core, id, 4);
        }
        core.persist_history_adopt(id, Some(HistoryScratch { epoch: a, store }));
        let n = core.blocks.lock().get(&id).map_or(0, |s| s.recs.len());
        assert_eq!(n > 0, !replaced, "replaced={replaced}: merged only into its own runtime's store");
        PersistFile::test_reset(id);
    }
}

/// B1-4 (the history window): a re-delivered hook judged for runtime A's
/// markless replay window, then paused; runtime B — with a replay window
/// of its own — takes the terminal. The hook is recorded nowhere: B's
/// window gets no scratch of A's past (R10 checked the window, then wrote
/// into whatever runtime was there).
#[test]
fn a_history_hook_is_recorded_only_in_its_own_window() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    let open_window = |core: &Core| {
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.replaying = Some(Instant::now());
            rt.history_hooks_off = true;
        }
    };
    test_install_held(&core, id, 4);
    open_window(&core);
    core.blocks.lock().entry(id).or_insert_with(blocks::BlockStore::empty).rotate("OUT".into());
    let (at, go) = testpoint::pause_for("history-hook-judged", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || {
        c2.persist_history_apply(id, 10, &blocks::BlockEvent { token: "OUT".into(), verb: blocks::HookVerb::Exec { cmd: "make".into() }, offset_in_chunk: 0 })
    });
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the hook was judged for A's window");
    test_install_held(&core, id, 4);
    open_window(&core);
    go.send(()).expect("go");
    assert!(join_within(job, 10, "the history hook"), "premise: it was a history hook");
    assert!(core.persist.lock().get(&id).is_some_and(|r| r.history.is_none()), "B's window holds nothing of A's past");
    PersistFile::test_reset(id);
}

/// B1-4 (Note and Kick publish): a verdict trusted for runtime A, paused
/// before it publishes; B takes the terminal and has its own status. A's
/// server note and A's takeover note never land on B (R10 published by
/// id). Control: unreplaced, they are published.
#[test]
fn a_late_holder_note_never_lands_on_a_successor() {
    for (verb, json) in [("hnote", r#"{"kind":"info","text":"from A's server"}"#), ("hkick", r#"{"by":"laptop"}"#)] {
        for replaced in [true, false] {
            let core = test_core();
            let id = Uuid::new_v4();
            add_ssh_terminal(&core, id);
            add_session(&core, id, 4);
            add_journal(&core, id);
            test_install_held(&core, id, 4);
            let (at, go) = testpoint::pause_for("holder-trusted", id);
            let c2 = core.clone();
            let job = std::thread::spawn(move || holder_at(&c2, id, 4, 0, verb, json));
            at.recv_timeout(Duration::from_secs(10)).expect("premise: trusted for A");
            if replaced {
                test_install_held(&core, id, 4);
            }
            core.persist_status(id, |s| s.note = "B's note".into());
            go.send(()).expect("go");
            join_within(job, 10, "the verdict");
            let note = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).map(|s| s.note).unwrap_or_default();
            assert_eq!(note == "B's note", replaced, "{verb} replaced={replaced}: {note:?}");
            PersistFile::test_reset(id);
        }
    }
}
/// B1-4 (the journal cut): A's reattach got as far as its journal splice
/// — paused inside the journal hold, right before the cut — when B took
/// the terminal. The cut (A's offsets) is never applied to the journal B
/// now owns: it is judged in that same journal hold.
#[test]
fn a_late_splice_never_cuts_a_successors_journal() {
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
    let abs = j.lock().absolute_len();
    let before = (j.lock().tail(), abs);
    let (at, go) = testpoint::pause_for("splice-enter", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json(false, "i1")));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's splice is about to take the terminal's runtime ownership (R13: no successor installs inside it)");
    add_session(&core, id, 4);
    test_install_held(&core, id, 4);
    go.send(()).expect("go");
    join_within(job, 10, "A's splice");
    let after = {
        let g = j.lock();
        (g.tail(), g.absolute_len())
    };
    assert_eq!(after, before, "B's journal is not cut with A's offsets");
    PersistFile::test_reset(id);
}

/// B1-4, typed lane: A's typed reattach settled and paused; a new typed
/// runtime B takes the tab with its own shells and queued chain. A's
/// subtree restore, chain stop, completion and status never touch B.
#[test]
fn a_paused_late_typed_reattach_leaves_its_successor_exactly_as_it_was() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    live_record(id, sid, &key, "");
    promote(&core, id);
    let (at, go) = testpoint::pause_for("attach-settled", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || hattach(&c2, id, false, "old"));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's typed attach settled");
    test_install_held(&core, id, 5);
    test_make_typed(&core, id);
    core.blocks.lock().get_mut(&id).expect("store").restore_tokens_all("OUT".into(), vec!["BLOGIN".into()], true);
    core.persist_status(id, |s| s.note = "B's note".into());
    if let Some(e) = crate::daemon::reestablish::reestablish_entry(id, vec!["B-step".into()], None, 5) {
        core.reestablish.lock().insert(id, e);
    }
    let before = owned(&core, id);
    go.send(()).expect("go");
    join_within(job, 10, "A's typed continuation");
    assert_eq!(owned(&core, id), before, "A's late typed continuation changed nothing of B");
    PersistFile::test_reset(sid);
}
/// B1-4: a holder's deliberate-end verdict (`hexit`) stamps the expected
/// exit only while its own spawn is still running — judged with the stamp
/// in one hold. Once that spawn's exit has begun (it left the sessions
/// map), a late verdict stamps nothing: the stamp is keyed by terminal, and
/// a successor's exit would consume it (R10 stamped by id after the
/// validating hold). Control: running, it is stamped.
#[test]
fn a_late_exit_verdict_never_stamps_a_successors_exit() {
    for running in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        if !running {
            core.sessions.lock().remove(&id);
        }
        holder_at(&core, id, 4, 0, "hexit", r#"{"code":0}"#);
        assert_eq!(test_attached(&core, id), Some(false), "premise: the verdict's runtime is there");
        assert!(core.persist.lock().get(&id).is_some_and(|r| r.hexit == Some(0)), "premise: the verdict was taken");
        assert_eq!(core.expected_exits.lock().contains(&id), running, "running={running}: stamped only for its own running spawn");
        PersistFile::test_reset(id);
    }
}

/// B1-4: the outer prompt retires THE typed runtime it was decided for.
/// Paused after its certification, a new typed runtime takes the terminal
/// meanwhile: it is left in place (R10's `map.remove(&id)` removed it).
#[test]
fn an_outer_prompt_removes_only_the_typed_runtime_it_retires() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let (at, go) = testpoint::pause_for("outer-pre-certified", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.persist_on_outer_pre(id));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the retirement reached its certification");
    test_install_held(&core, id, 5);
    test_make_typed(&core, id);
    let successor = test_epoch(&core, id);
    go.send(()).expect("go");
    join_within(job, 10, "the outer prompt");
    assert_eq!(core.persist.lock().get(&id).map(|r| r.epoch), Some(successor), "the successor runtime stays");
    PersistFile::test_reset(sid);
}

/// B1-4: a remote kill of one incarnation ends only that incarnation's
/// runtime — the checkpoint file is shared by every incarnation (pure).
#[test]
fn a_remote_end_hits_only_its_own_incarnations_runtime() {
    let core = test_core();
    let id = Uuid::new_v4();
    test_install_held(&core, id, 4);
    let killed = Uuid::new_v4();
    let map = core.persist.lock();
    let rt = map.get(&id).expect("runtime");
    assert!(!remote_end_hits(rt, rt.file_id, killed, "i1"), "a successor incarnation (another remote id) is not the one ended");
    assert!(remote_end_hits(rt, rt.file_id, rt.file.hold_id_or(rt.file_id), "i1"), "control: its own incarnation is");
}

// ───────────────────── B1-5: a failed drain with no verdict ─────────────────────

/// B1-5 (Astra 8, second half): a held spawn bound to a watching reconnect
/// rung exits and its drain FAILS before either `hattach` or `hexit` was
/// consumed — the session may have ended on purpose (the very output not
/// seen). Its end is unconfirmed: no automatic retry (R10 required
/// `attached`, so the rung retried a deliberately ended session). Control:
/// a drained exit of the same shape is the ladder's to judge.
#[test]
fn a_failed_drain_before_any_verdict_is_unconfirmed() {
    for drained in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        add_journal(&core, id);
        test_install_held(&core, id, 3);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
        }
        let rung = reconnect::test_watch(&core, id);
        assert!(core.bind_reconnect_spawn(id, rung, 3), "premise: the rung watches spawn 3");
        let drain = session::exit_drain(id).expect("session");
        session::drain_settle(&drain, drained);
        core.on_exit(id, 3, Some(255));
        let note = core.state.lock().terminal(id).and_then(|t| t.persist.clone()).map(|s| s.note).unwrap_or_default();
        assert_eq!(note == UNCONFIRMED_NOTE, !drained, "drained={drained}: unconfirmed exactly when the drain failed ({note:?})");
        if !drained {
            assert!(!core.reconnects.lock().contains_key(&id), "an unconfirmed end is never retried on its own");
        }
        PersistFile::test_reset(id);
    }
}

// ───────────────────── B1-7: locks ─────────────────────

/// B1-7 (Astra lock table): checkpoint writes are ordered PER FILE. One
/// file's write, paused inside its own ordering lock, never holds up
/// another terminal's checkpoint (R10: one mutex across every write).
#[test]
fn one_checkpoint_write_never_waits_for_another_files() {
    let (x, y) = (Uuid::new_v4(), Uuid::new_v4());
    let (at, go) = testpoint::pause_for("checkpoint-write", x);
    let slow = std::thread::spawn(move || PersistFile::default().save_checked(x).is_ok());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: X's write holds its ordering lock");
    let other = std::thread::spawn(move || PersistFile::default().save_checked(y).is_ok());
    assert!(join_within(other, 10, "Y's checkpoint waited for X's write"), "Y's checkpoint is written");
    go.send(()).expect("go");
    assert!(join_within(slow, 10, "X's write"), "X's checkpoint is written");
    PersistFile::test_reset(x);
    PersistFile::test_reset(y);
}

/// B1-7: the pipe-lane routing decision reads the host store with the
/// global `state` lock RELEASED (the store may read its file or wait behind
/// a durable write of it): paused inside the host lookup, `state` is free.
#[test]
fn the_pipe_lane_host_lookup_never_holds_state() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    require_embedded_holders(&["u@h".to_string()]);
    let (at, go) = testpoint::pause_for("pipe-host-lookup", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.pipe_lane_host_due(id));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the host lookup is under way");
    assert!(core.state.try_lock().is_some(), "state is not held across the host store");
    go.send(()).expect("go");
    let _ = join_within(job, 10, "the lookup");
}

// ───────────────────── the fallback path stays intact ─────────────────────

/// Control for B1-6's retirement: the fallback shell's own hooks are still
/// accepted (the token is retired for LATER creations, not for the shell
/// that runs it).
#[test]
fn a_retired_token_still_hooks_its_own_fallback_shell() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let c = created_token(&core, id);
    let written = capture_writes(&core, id);
    hook(&core, id, &c, init_verb());
    hook(&core, id, &c, pre_verb(0, 1, "/home/u"));
    assert_eq!(accepted_at(&core, id, &c), Some(1), "the fallback shell is hooked");
    assert!(written.lock().is_empty(), "premise: nothing held, nothing typed");
    PersistFile::test_reset(sid);
}
