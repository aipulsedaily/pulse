//! Round 12, section B1: the attach-only token, instance-dependent
//! evidence, the credential's fail-closed decision, retired continuations,
//! the promotion reservation, an unconfirmed runtime after a failed
//! payload, and logging under locks — production-path tests. Interleavings
//! are forced with testpoints (never a sleep); every premise is asserted;
//! each test fails when the fix it pins is reverted (the mutations are
//! recorded in `scratchpad/r12-b1.md`).
//!
//! A child of `persist` (registered there), like `r11_b1_tests`.

use super::*;
use crate::daemon::lockorder_tests::{
    add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, require_embedded_holders, test_core,
};
use crate::daemon::{blocks, testpoint, ClientConn, Core};
use std::sync::atomic::AtomicBool;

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

fn holder_as(core: &Core, id: Uuid, gen: u64, token: String, abs: u64, verb: &str, json: &str) {
    core.on_holder_event(id, gen, HolderAt { abs, alt: false }, &blocks::BlockEvent {
        token,
        verb: blocks::HookVerb::Holder { verb: verb.into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

fn holder_at(core: &Core, id: Uuid, gen: u64, abs: u64, verb: &str, json: &str) {
    holder_as(core, id, gen, test_htok(core, id), abs, verb, json);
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

fn init_verb() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() }
}

fn accepted_at(core: &Core, id: Uuid, token: &str) -> Option<usize> {
    match core.blocks.lock().get(&id).and_then(|s| s.scope_of(token)) {
        Some(blocks::HookScope::Nested { depth }) => Some(depth),
        _ => None,
    }
}

fn note(core: &Core, id: Uuid) -> String {
    core.state.lock().terminal(id).and_then(|t| t.persist.clone()).map(|s| s.note).unwrap_or_default()
}

/// A live typed record: the recorded shell `T0` (verified, with
/// completion state, the nested marker and a CLI key) of instance "old".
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
        verified_v: VERIFIED_V,
        hooks_verified: true,
        comp_shells: vec![(1, "bash".into(), true)],
        nested_open: true,
        cli_block: Some((1, 42)),
        inst: "old".into(),
        pending_token: pending.to_string(),
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
}

/// A client subscribed to terminal `id`: its frames arrive on the receiver.
fn subscribed_client(core: &Core, id: Uuid) -> std::sync::mpsc::Receiver<Arc<[u8]>> {
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let mut attached = HashSet::new();
    attached.insert(id);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(attached), alive: AtomicBool::new(true), sock: None, token: None, scope: 0, self_session: None, proto: 12 });
    core.clients.lock().push(c);
    rx
}

fn client_attached(core: &Core, id: Uuid) -> bool {
    core.clients.lock().iter().any(|c| c.attached.lock().contains(&id))
}

// ───────────────────── B1-1: the attach-only token ─────────────────────

/// B1-1 (Astra 1, Neon 1 F3, Neon 2 N11-3): a promotion whose checkpoint
/// cannot be rewritten in front of a LIVE session reattaches only. Its rc
/// must carry a throwaway token of its own — never the live shell's `T0`.
/// An (older) holder that still runs the rc on a refusal starts a plain
/// shell with it: that shell's hook settles the fallback, and the live
/// session's record must come out of it untouched — `T0` still its token,
/// never retired, the session still live. R11 put `T0` in the rc: the
/// fallback shell ran the live shell's identity and its hook retired it.
#[test]
fn an_attach_only_fallback_never_runs_or_retires_the_live_token() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    live_record(id, sid, &key, "");
    let path = test_checkpoint_path(sid);
    crate::daemon::privfile::test_fail_writes(&path, true);
    promote(&core, id);
    crate::daemon::privfile::test_fail_writes(&path, false);
    let (rc_token, attach_only) = core.persist.lock().get(&id).map(|r| (r.typed_new_token.clone(), r.typed_attach_only)).expect("premise: promoted");
    assert!(attach_only, "premise: attach-only (the checkpoint could not be rewritten)");
    assert!(!rc_token.is_empty() && rc_token != "T0" && rc_token != "L1", "the rc's token is a throwaway of its own: {rc_token}");
    // The refusal's fallback shell (an older holder runs the rc) speaks.
    hook(&core, id, &rc_token, init_verb());
    assert!(core.persist.lock().get(&id).is_none(), "premise: the promotion fell back");
    let disk = PersistFile::load(sid);
    assert_eq!(disk.typed_token, "T0", "the live session keeps its own token: {disk:?}");
    assert!(!disk.retired_tokens.contains(&"T0".to_string()), "the live token is never retired: {:?}", disk.retired_tokens);
    assert!(disk.session_live, "the live session is still the record's");
    PersistFile::test_reset(sid);
}

/// B1-1 (Astra 1): the fallback settlement's retirement could not be
/// written (the checkpoint write fails). The NEXT promotion — which reads
/// the disk, still naming the consumed token as the creation candidate —
/// must neither run that token again nor reuse the abandoned unsettled
/// incarnation. R11 ignored the failed `persist_run`: the next creation ran
/// the fallback shell's token (two real shells, one history identity).
#[test]
fn a_retirement_that_failed_to_save_is_still_honoured_by_the_next_promotion() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let c = created_token(&core, id);
    let hold1 = PersistFile::load(sid).hold_id;
    let path = test_checkpoint_path(sid);
    crate::daemon::privfile::test_fail_writes(&path, true);
    hook(&core, id, &c, init_verb());
    crate::daemon::privfile::test_fail_writes(&path, false);
    assert!(core.persist.lock().get(&id).is_none(), "premise: the promotion fell back");
    let disk = PersistFile::load(sid);
    assert_eq!((disk.pending_token.as_str(), disk.pending), (c.as_str(), true), "premise: the retirement never reached the disk: {disk:?}");
    // A later episode: a new login shell, a genuine promotion.
    hooked_bash_clear(id);
    core.blocks.lock().get_mut(&id).expect("store").restore_tokens_all("OUT".into(), vec!["L2".into()], true);
    promote(&core, id);
    let c2 = created_token(&core, id);
    assert_ne!(c2, c, "the next creation runs a token of its own");
    let disk = PersistFile::load(sid);
    assert_ne!(disk.hold_id, hold1, "the abandoned unsettled incarnation is not reused");
    assert!(disk.retired_tokens.contains(&c), "the owed retirement reached the disk with this save: {:?}", disk.retired_tokens);
    PersistFile::test_reset(sid);
}

// ───────────────────── B1-2: instance-dependent evidence ─────────────────────

/// B1-2 (Astra 2, Neon 1 F2), typed lane: a reattach finds ANOTHER holder
/// instance ("new") and no creation candidate was recorded — the found
/// instance is committed at once. In that same transition the record must
/// drop everything the OLD instance's shells earned (verification,
/// completion, nested marker, CLI key), keeping the tokens. Then a crash, a
/// reload from disk and a SECOND idle reattach of "new" — before any fresh
/// hook: now the instance is "the same", and nothing of the old instance
/// may be restored or credited. R11 withheld it from the live store on the
/// first reattach only; the record kept it, and the second reattach
/// credited it.
#[test]
fn a_second_reload_before_any_hook_restores_nothing_of_the_old_instance() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    live_record(id, sid, &key, "");
    promote(&core, id);
    hattach(&core, id, false, "new");
    let disk = PersistFile::load(sid);
    assert_eq!(disk.inst, "new", "premise: the found instance is committed");
    assert!(
        disk.verified_tokens.is_empty() && !disk.hooks_verified && disk.comp_shells.is_empty() && !disk.nested_open && disk.cli_block.is_none(),
        "the old instance's evidence leaves the record in the transition that changes its instance: {disk:?}"
    );
    assert_eq!(disk.nested_tokens, vec!["T0".to_string()], "the tokens authentication needs stay");
    drop(core);
    // A new daemon; reattach #2 of the same (idle) instance.
    let core = test_core();
    typed_tab(&core, id, "L2");
    promote(&core, id);
    hattach(&core, id, false, "new");
    assert_eq!(accepted_at(&core, id, "T0"), Some(1), "the found shell's token is restored at its depth");
    assert!(!core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(1)), "no verification the found shells never earned");
    assert!(core.comp_snapshot(id).is_empty(), "no completion state of the old instance");
    assert!(!core.cli_blocks.lock().contains_key(&id), "no CLI key of the old instance");
    PersistFile::test_reset(sid);
}

/// B1-2, the Pulse ssh lane: the same transition. A reattach that finds
/// another instance drops the old instance's verification, completion,
/// nested marker and CLI key from the record it saves; a reload and a
/// second reattach of that instance (the same one now) restores none of
/// them. Control: the tokens are restored.
#[test]
fn a_pulse_lane_instance_change_drops_the_old_instances_evidence_durably() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    let seed = |core: &Core| {
        test_install_held(core, id, 4);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.expect_reattach = true;
            rt.staged = None;
        }
    };
    seed(&core);
    test_edit_file(&core, id, |f| {
        f.inst = "old".into();
        f.outer_token = "AOUT".into();
        f.verified_tokens = vec!["AOUT".into()];
        f.verified_v = VERIFIED_V;
        f.hooks_verified = true;
        f.comp_shells = vec![(0, "bash".into(), true)];
        f.nested_open = true;
        f.cli_block = Some((1, 2));
    });
    holder_at(&core, id, 4, 0, "hattach", &attach_json(false, "new"));
    let disk = PersistFile::load(id);
    assert_eq!(disk.inst, "new", "premise: the found instance is recorded");
    assert!(
        disk.verified_tokens.is_empty() && disk.comp_shells.is_empty() && !disk.nested_open && disk.cli_block.is_none(),
        "dropped in the same save: {disk:?}"
    );
    assert!(!core.nested_open.lock().contains(&id) && !core.cli_blocks.lock().contains_key(&id), "and not restored now");
    // Reload: a new daemon's runtime from the disk, a second reattach.
    drop(core);
    let core = test_core();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    seed(&core);
    test_edit_file(&core, id, |f| *f = PersistFile::load(id));
    holder_at(&core, id, 4, 0, "hattach", &attach_json(false, "new"));
    let tokens = core.blocks.lock().get(&id).map(|s| s.tokens());
    assert_eq!(tokens.map(|t| t.0), Some("AOUT".to_string()), "control: the token is restored");
    assert!(!core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(0)), "but not credited as verified");
    assert!(core.comp_snapshot(id).is_empty() && !core.nested_open.lock().contains(&id) && !core.cli_blocks.lock().contains_key(&id), "nothing of the old instance");
    PersistFile::test_reset(id);
}

// ───────────────────── B1-3: credentials fail closed ─────────────────────

/// A typed runtime of a pwsh tab with transport evidence `transport`, its
/// PTY writes captured.
fn auth_rig(transport: nesthook::Evidence) -> (Arc<Core>, Uuid, Uuid, Arc<Mutex<Vec<u8>>>) {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.typed_transport = transport;
    }
    let written = capture_writes(&core, id);
    (core, id, sid, written)
}

const ACK: &str = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;

/// B1-3 (the lead's product decision; Astra 3, Neon 2 N11-2): a typed
/// episode whose transport cannot be proven (Unknown — a WSL tab, an
/// ambiguous or unreadable Windows process) never gets the credential.
/// The reader still gets an answer: the refusal line for its nonce, so it
/// falls back cleanly — and the status says why, through the fallback's
/// settlement too. R11 answered Unknown with the credential.
#[test]
fn an_unproven_transport_withholds_the_credential_and_refuses_cleanly() {
    let (core, id, sid, written) = auth_rig(nesthook::Evidence::Unknown);
    let nonce = core.persist.lock().get(&id).map(|r| r.nonce.clone()).expect("runtime");
    holder_at(&core, id, 5, 0, "hauth", ACK);
    let out = String::from_utf8_lossy(&written.lock()).into_owned();
    assert!(!out.contains(pulse_hold::verbs::SECRET_PREFIX), "the credential is withheld: {out:?}");
    assert_eq!(out, format!("PULSE-NOAUTH:{nonce}\x15"), "the refusal for exactly this read, so the holder falls back");
    assert_eq!(note(&core, id), AUTH_WITHHELD_NOTE, "the status says why");
    // The reader's close notice gets nothing more.
    holder_at(&core, id, 5, 0, "hauth", r#"{"closed":1,"ack":1}"#);
    assert_eq!(String::from_utf8_lossy(&written.lock()), out.as_str(), "one decision per read");
    // The fallback shell speaks: the settlement keeps the reason.
    let c = created_token(&core, id);
    hook(&core, id, &c, init_verb());
    assert!(core.persist.lock().get(&id).is_none(), "premise: fell back");
    assert_eq!(note(&core, id), AUTH_WITHHELD_NOTE, "the fallback's status keeps the reason");
    PersistFile::test_reset(sid);
}

/// Every PTY write call, separately; each call accepts at most `cap` bytes.
struct Short {
    calls: Arc<Mutex<Vec<Vec<u8>>>>,
    cap: usize,
}
impl std::io::Write for Short {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let n = b.len().min(self.cap);
        self.calls.lock().push(b[..n].to_vec());
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// B1-3 (Astra 3): the credential's ONE write call is cut short. That is
/// a failed delivery: the rest of the credential is never written after
/// it (by then another reader may own the tty), the read is not reopened
/// nor turned into a refusal. R11's `write_all` looped and wrote the rest.
#[test]
fn a_short_credential_write_is_a_failed_delivery_never_continued() {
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
        s.writer = Arc::new(Mutex::new(Box::new(Short { calls: calls.clone(), cap: 20 })));
    }
    holder_at(&core, id, 4, 0, "hauth", ACK);
    let w = calls.lock().clone();
    assert_eq!(w.len(), 1, "one write call, never continued: {:?}", w.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect::<Vec<_>>());
    assert_eq!(w[0].len(), 20, "premise: the write was cut short");
    let (auth, connecting) = core.persist.lock().get(&id).map(|r| (r.auth, r.connecting.is_some())).expect("runtime");
    assert_eq!((auth, connecting), (AuthState::Answered, false), "a failed delivery: never reopened, no hold");
    holder_at(&core, id, 4, 0, "hauth", r#"{"closed":1,"ack":1}"#);
    assert_eq!(calls.lock().len(), 1, "nor turned into a refusal");
    PersistFile::test_reset(id);
}

// ───────────────────── B1-4: retired continuations ─────────────────────

/// B1-4 (Astra 6): the outer prompt retiring typed runtime A is paused
/// after its certification; a new typed runtime B takes the tab and its
/// program enters the alternate screen. A's retirement must leave B's
/// screen and journal exactly as they are. R11 called
/// `typed_leave_dead_screen` before comparing the epoch: B's full-screen
/// program was thrown off its screen (`ESC[?1049l` into B's stream).
#[test]
fn a_retired_typed_runtime_never_leaves_a_successors_full_screen() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let (at, go) = testpoint::pause_for("outer-pre-certified", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.persist_on_outer_pre(id));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's retirement reached its certification");
    test_install_held(&core, id, 5);
    test_make_typed(&core, id);
    let successor = test_epoch(&core, id);
    let term = core.sessions.lock().get(&id).map(|s| s.term.clone()).expect("session");
    core.ingest(id, &term, &mut crate::daemon::ImmediateProcessor::new(), b"\x1b[?1049hB's full-screen program", false);
    let j = core.journal(id).expect("journal");
    let before = j.lock().tail();
    assert!(serialize::is_alt_screen(&term.lock()), "premise: B is on the alternate screen");
    go.send(()).expect("go");
    join_within(job, 10, "A's outer prompt");
    assert_eq!(test_epoch(&core, id), successor, "premise: B's runtime stays");
    assert_eq!(j.lock().tail(), before, "nothing of A's appended to B's stream");
    assert!(serialize::is_alt_screen(&term.lock()), "B's program keeps its screen");
    PersistFile::test_reset(sid);
}

/// B1-4 (Astra 6, the splice tail): A's reattach spliced its journal and
/// is paused before it publishes the preface and resets the clients; B (a
/// successor runtime in the same session — a typed episode's tab keeps its
/// session) takes the terminal with its own preface and a subscribed GUI.
/// A must publish nothing: B's preface stays, the client stays attached
/// and gets no Reset. R11 published both with no owner. Control: unreplaced,
/// A publishes (the client is reset).
#[test]
fn a_late_splice_never_publishes_into_a_successors_preface_or_clients() {
    for replaced in [true, false] {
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
        let rx = subscribed_client(&core, id);
        let abs = j.lock().absolute_len();
        let (at, go) = testpoint::pause_for("splice-enter", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json(false, "i1")));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's splice is about to take the terminal's runtime ownership (R13: no successor installs inside it — see r13_b_tests)");
        if replaced {
            test_install_held(&core, id, 3);
            if let Some(s) = core.sessions.lock().get(&id) {
                s.preface.lock().push_info_line("B's preface");
            }
        }
        let preface_before = core.sessions.lock().get(&id).map(|s| s.preface.lock().bytes.clone()).unwrap_or_default();
        go.send(()).expect("go");
        join_within(job, 10, "A's splice");
        let preface_after = core.sessions.lock().get(&id).map(|s| s.preface.lock().bytes.clone()).unwrap_or_default();
        let reset = rx.try_iter().count() > 0;
        if replaced {
            assert_eq!(preface_after, preface_before, "B's preface is not replaced by A's");
            assert!(client_attached(&core, id), "B's GUI stays subscribed");
            assert!(!reset, "and gets no Reset of A's");
        } else {
            assert!(!client_attached(&core, id) && reset, "control: A's own publication resets the client");
        }
        PersistFile::test_reset(id);
    }
}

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

/// B1-4 (Astra 6, history adoption's post-merge effects): A's history
/// merge closed the retained `claude` whose key is the terminal's CLI
/// block; paused right after the merge's hold, successor B takes the
/// terminal and restores the SAME CLI key (a reattach of that session
/// restores it from the checkpoint). A's continuation must neither clear
/// B's CLI key nor publish its stale block snapshot to B's GUI. R11 cleared
/// the CLI key by id (compare, then remove) and notified after the locks
/// were gone. Control: A's own merge clears the key it closed.
#[test]
fn a_late_history_merge_never_clears_a_successors_cli_key_or_publishes_into_it() {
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
        let rx = subscribed_client(&core, id);
        let (at, go) = testpoint::pause_for("history-merged", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || c2.persist_history_adopt(id, Some(HistoryScratch { epoch: a, store: scratch })));
        at.recv_timeout(Duration::from_secs(10)).expect("premise: A's merge is done");
        assert!(core.blocks.lock().get(&id).is_some_and(|s| s.recs.iter().any(|r| r.end_off == Some(150))), "premise: the merge closed the record");
        if replaced {
            test_install_held(&core, id, 4);
            core.cli_blocks.lock().insert(id, key);
        }
        go.send(()).expect("go");
        join_within(job, 10, "A's merge continuation");
        let frames = rx.try_iter().count();
        if replaced {
            assert_eq!(core.cli_blocks.lock().get(&id).copied(), Some(key), "B's CLI key stays");
            assert_eq!(frames, 0, "no stale block snapshot of A's reaches B's GUI");
        } else {
            assert!(!core.cli_blocks.lock().contains_key(&id), "control: the closed CLI's key is cleared");
            assert!(frames > 0, "control: A's own merge is published");
        }
        PersistFile::test_reset(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// B1-4 (Astra 6, the remote end): a remote kill of incarnation S1 is
/// recorded from the checkpoint while a successor (its own incarnation S2)
/// takes the file. The end must never overwrite the successor: after a
/// disk reload the record names S2, live. Legs:
///  - "saved after": the end was decided (no runtime owned the file) and
///    is paused before its write; the successor's runtime saves meanwhile;
///  - "job in flight": the successor's save was TAKEN after the decision
///    but is written only after the end's write (its sequence is newer —
///    the end's must be older, so the successor's write still lands);
///  - "plan saved": the successor's pre-install save lands between the
///    end's read of the file and its decision (an older sequence than the
///    end's: only the on-disk comparison under the per-file guard stops it).
///
/// R11 saved its stale copy with a NEW sequence. Control: with no
/// successor, S1 is recorded ended.
#[test]
fn a_remote_end_never_overwrites_a_successors_checkpoint() {
    for leg in ["saved after", "job in flight", "plan saved", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        let (s1, s2) = (Uuid::new_v4(), Uuid::new_v4());
        PersistFile { v: 1, hold_id: Some(s1), session_live: true, inst: "i1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
        let successor_file = || PersistFile { v: 1, hold_id: Some(s2), session_live: true, inst: "i2".into(), secret: "cd".repeat(32), ..Default::default() };
        let point = if leg == "plan saved" { "remote-end-loaded" } else { "remote-end-decided" };
        let (at, go) = testpoint::pause_for(point, id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || {
            let ended = c2.remote_end_identities(s1);
            c2.persist_remote_ended(s1, &ended)
        });
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the end reached its pause");
        let mut in_flight = None;
        match leg {
            "saved after" | "job in flight" => {
                test_install_held(&core, id, 4);
                test_edit_file(&core, id, |f| *f = successor_file());
                let j = core.persist.lock().get(&id).map(|rt| SaveJob::of(id, rt)).expect("runtime");
                if leg == "saved after" {
                    core.persist_run(j).expect("premise: the successor's checkpoint is written");
                } else {
                    in_flight = Some(j);
                }
            }
            "plan saved" => successor_file().save_checked(id).expect("premise: the successor's plan is saved"),
            _ => {}
        }
        go.send(()).expect("go");
        join_within(job, 10, "the remote end");
        if let Some(j) = in_flight {
            core.persist_run(j).expect("the successor's checkpoint is written after the end");
        }
        let disk = PersistFile::load(id);
        if leg == "control" {
            assert_eq!((disk.hold_id, disk.session_live), (Some(s1), false), "control: the ended incarnation is recorded ended");
        } else {
            assert_eq!((disk.hold_id, disk.session_live, disk.inst.as_str()), (Some(s2), true, "i2"), "({leg}) the successor's checkpoint survives: {disk:?}");
        }
        PersistFile::test_reset(id);
    }
}

// ───────────────────── B1-5: a slow promotion ─────────────────────

/// B1-5 (Astra "slow promotion"): episode A's promotion holds the
/// terminal's reservation through a slow delivery. Meanwhile episode B
/// (another login shell) is in front and its one init asks to promote: it
/// is turned away by A's reservation. A's delivery completes, finds its
/// episode gone and releases — B must be promoted then (re-evaluated). R11
/// dropped B: its init was consumed and A's completion cleared the flag.
#[test]
fn a_slow_promotion_never_swallows_another_episodes_promotion() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "LA");
    PersistFile::test_reset(sid);
    let ep_a = core.typed_episode(id, 1).expect("premise: episode A");
    let res = core.typed_reserve(&ep_a).expect("premise: A reserves (its delivery is slow)");
    // Episode B: a new login shell in front.
    core.blocks.lock().get_mut(&id).expect("store").restore_tokens_all("OUT".into(), vec!["LB".into()], true);
    let ep_b = core.typed_episode(id, 1).expect("premise: episode B");
    core.typed_promote(ep_b);
    assert!(core.persist.lock().get(&id).is_none(), "premise: B was turned away by A's reservation");
    // A's delivery completes.
    core.typed_delivered(ep_a, res, true, false);
    let login = core.persist.lock().get(&id).map(|r| r.typed_login_token.clone());
    assert_eq!(login.as_deref(), Some("LB"), "B's promotion ran once A's reservation was released");
    PersistFile::test_reset(sid);
}

// ───────────────────── B1-6: a failed promotion payload ─────────────────────

/// B1-6 (Astra "decoder failure", agreed with A4): the promotion reports
/// (stamped with its attach nonce) that it did not exec the attach client
/// — its packed rc could not be decoded. Exactly that unconfirmed runtime
/// is retired, the status says why, and the tab can be promoted again.
/// Controls: a report after the client ran (`hauth`) changes nothing; a
/// report under a foreign token is inert. R11 left the runtime in place,
/// rejecting every later promotion of the tab.
#[test]
fn a_promotion_that_reports_it_did_not_start_retires_its_runtime() {
    for leg in ["undecoded", "after hauth", "foreign token"] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, _) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        let epoch = promote(&core, id);
        let nonce = core.persist.lock().get(&id).map(|r| r.nonce.clone()).expect("runtime");
        if leg == "after hauth" {
            holder_at(&core, id, 5, 0, "hauth", r#"{}"#);
        }
        let token = if leg == "foreign token" { "ffffffffffffffff".to_string() } else { nonce };
        holder_as(&core, id, 5, token, 0, "hnote", r#"{"kind":"promo","text":"undecoded"}"#);
        let now = test_epoch(&core, id);
        if leg == "undecoded" {
            assert_eq!(now, 0, "the unconfirmed runtime is retired");
            assert!(note(&core, id).contains("could not start"), "the status says why: {:?}", note(&core, id));
            assert!(!typed_promotion_is_pending(id), "the pending promotion is released");
            hooked_bash_clear(id);
            assert_ne!(promote(&core, id), epoch, "the tab can be promoted again");
        } else {
            assert_eq!(now, epoch, "({leg}) the runtime stays");
        }
        PersistFile::test_reset(sid);
    }
}

/// B1-6: the promotion's injection stops unanswered (its init timeout:
/// a shell that printed nothing) — exactly the runtime that promotion
/// installed is retired, through the production stop path. Control: a
/// runtime whose attach client ran (`hauth`) stays.
#[test]
fn a_promotion_payload_that_stops_unanswered_retires_only_its_runtime() {
    for ran in [false, true] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, _) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        let epoch = promote(&core, id);
        assert!(core.nesthooks.lock().contains_key(&id), "premise: the promotion payload is armed");
        if ran {
            holder_at(&core, id, 5, 0, "hauth", r#"{}"#);
        }
        core.remove_nesthook_as(id, None, Some("the nested shell never reported its hooks"));
        assert_eq!(test_epoch(&core, id) == epoch, ran, "ran={ran}: retired exactly when the client never ran");
        PersistFile::test_reset(sid);
    }
}

// ───────────────────── B1-7: logging under locks ─────────────────────

/// What the logger asks: which global locks this thread holds now.
type HeldProbe = Box<dyn Fn() -> Vec<&'static str>>;

thread_local! {
    /// The locks the current test thread must not hold while logging.
    static LOCK_PROBE: std::cell::RefCell<Option<HeldProbe>> = const { std::cell::RefCell::new(None) };
    static LOGGED: std::cell::RefCell<Vec<(String, Vec<&'static str>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

struct ProbeLogger;
impl log::Log for ProbeLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, r: &log::Record) {
        LOCK_PROBE.with(|p| {
            if let Some(f) = p.borrow().as_ref() {
                let held = f();
                LOGGED.with(|l| l.borrow_mut().push((r.args().to_string(), held)));
            }
        });
    }
    fn flush(&self) {}
}
static PROBE_LOGGER: ProbeLogger = ProbeLogger;

fn install_probe(core: &Arc<Core>) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = log::set_logger(&PROBE_LOGGER);
        log::set_max_level(log::LevelFilter::Info);
    });
    let c = core.clone();
    LOCK_PROBE.with(|p| {
        *p.borrow_mut() = Some(Box::new(move || {
            let mut held = Vec::new();
            if c.persist.try_lock().is_none() {
                held.push("persist");
            }
            if c.sessions.try_lock().is_none() {
                held.push("sessions");
            }
            held
        }))
    });
    LOGGED.with(|l| l.borrow_mut().clear());
}

/// B1-7 (Astra lock table): the staged chain is armed under `sessions →
/// persist → reestablish`, and its diagnostic is written only after they
/// are released (the daemon's logger writes a file synchronously). R11
/// logged inside `reestablish_entry`, under both.
#[test]
fn a_staged_chain_is_logged_after_its_locks_are_released() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    test_install_held(&core, id, 4);
    let epoch = test_epoch(&core, id);
    install_probe(&core);
    core.persist_commit_staged(id, epoch, Staged { rotation: None, f2: Some((vec!["ssh inner".into()], None)), notices: Vec::new() });
    LOCK_PROBE.with(|p| *p.borrow_mut() = None);
    let logged = LOGGED.with(|l| l.borrow().clone());
    let armed: Vec<_> = logged.iter().filter(|(m, _)| m.contains("nested chain re-establish armed")).collect();
    assert_eq!(armed.len(), 1, "premise: the chain was armed and said so: {logged:?}");
    assert!(armed[0].1.is_empty(), "logged with no global lock held (held: {:?})", armed[0].1);
    assert!(core.reestablish.lock().contains_key(&id), "the chain is armed");
    PersistFile::test_reset(id);
}
