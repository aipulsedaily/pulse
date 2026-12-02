//! Round 10, section B: the typed lane's tokens, the auth secret, held
//! input, uploads and holder-event identity — production-path tests. Each
//! forces its interleaving with testpoints (never a sleep), asserts its
//! premise, and fails when the fix it pins is reverted (the mutations are
//! recorded in `scratchpad/r10-b.md`).
//!
//! A child of `persist` (registered there): the runtime's private fields
//! are set directly where a test needs a state the production path reaches
//! only through a live holder.

use super::*;
use crate::daemon::lockorder_tests::{
    add_journal, add_session, add_ssh_terminal, add_typed_tab, capture_writes, join_within, require_embedded_holders, test_core,
};
use crate::daemon::{blocks, nesthook, procinfo, testpoint, Core};

/// A watch on a process that runs for the whole test (this one).
fn live(gen: u64) -> nesthook::Evidence {
    nesthook::Evidence::Watched(gen, vec![Arc::new(procinfo::ProcWatch::new(std::process::id()))])
}

/// A pwsh tab (spawn 5) whose typed ssh is in front: its depth-1 login
/// shell carries `login`, the tab's own shell `OUT` (both verified), and
/// persistence is allowed for the host. Returns (typed session id, key).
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

/// The production promotion of the episode in front (`typed_arm`): its
/// runtime's epoch.
fn promote(core: &Arc<Core>, id: Uuid) -> u64 {
    let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
    core.typed_arm(ep);
    core.persist.lock().get(&id).filter(|r| r.typed.is_some()).map(|r| r.epoch).expect("premise: promoted")
}

fn created_token(core: &Core, id: Uuid) -> String {
    core.persist.lock().get(&id).map(|r| r.typed_new_token.clone()).unwrap_or_default()
}

fn holder(core: &Core, id: Uuid, verb: &str, json: &str) {
    let token = test_htok(core, id);
    core.on_holder_event(id, 5, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
        token,
        verb: blocks::HookVerb::Holder { verb: verb.into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

fn hattach(core: &Core, id: Uuid, created: bool, inst: &str) {
    holder(
        core,
        id,
        "hattach",
        &format!(
            r#"{{"v":2,"created":{created},"pid":1,"inst":"{inst}","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":false}}"#
        ),
    );
}

/// A shell's hook, through the production ingest entry.
fn hook(core: &Core, id: Uuid, token: &str, verb: blocks::HookVerb) {
    core.on_block_event(id, 5, blocks::BlockEvent { token: token.into(), verb, offset_in_chunk: 0 });
}

fn init_verb() -> blocks::HookVerb {
    blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() }
}

fn pre_verb(exit: i64, n: u32, cwd: &str) -> blocks::HookVerb {
    blocks::HookVerb::Pre { exit: Some(exit), n, cwd: cwd.into(), native: None }
}

/// The nested depth `token` is accepted at now (None: rejected).
fn accepted_at(core: &Core, id: Uuid, token: &str) -> Option<usize> {
    match core.blocks.lock().get(&id).and_then(|s| s.scope_of(token)) {
        Some(blocks::HookScope::Nested { depth }) => Some(depth),
        _ => None,
    }
}

fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

// ───────────────────── item 1: the typed creation token ─────────────────────

/// B1 (all five reviewers): a NEW typed incarnation's creation token is on
/// disk before the promotion that carries it is typed, so a crash between
/// the holder's creation and Pulse settling its `hattach` — a new daemon,
/// everything reloaded from disk — still accepts that shell's hooks (R9
/// recorded the LOGIN token and minted the creation token after the save:
/// the live shell's hooks were rejected for good).
#[test]
fn a_typed_creation_cut_off_before_its_attach_is_recognized_after_a_reload() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let created = created_token(&core, id);
    assert!(!created.is_empty() && created != "L1", "premise: a creation token of its own");
    // The arm point: the promotion carrying `created` is armed, not typed
    // yet — and the disk already names it.
    assert!(core.nesthooks.lock().contains_key(&id), "premise: the promotion is armed");
    let disk = PersistFile::load(sid);
    assert!(disk.pending && !disk.session_live, "premise: an unsettled new incarnation");
    assert_eq!(disk.typed_token, created, "the creation token is recorded before the promotion is typed");
    assert_eq!(disk.pending_token, created, "…as the token a creation under this incarnation uses");
    // The holder created the session (its shell runs `created`); Pulse
    // dies before the `hattach` is settled.
    drop(core);
    // A new daemon, a new login shell: everything comes from the disk.
    let core = test_core();
    typed_tab(&core, id, "L2");
    promote(&core, id);
    assert_eq!(created_token(&core, id), created, "the reused unsettled incarnation creates with the token it recorded");
    hattach(&core, id, false, "c1");
    assert_eq!(test_attached(&core, id), Some(false), "premise: the holder found the session");
    hook(&core, id, &created, pre_verb(0, 3, "/home/u"));
    assert_eq!(accepted_at(&core, id, &created), Some(1), "the live shell's hooks are accepted at its depth");
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(1)), "its own hook verified it (not dropped as a spoof)");
    PersistFile::test_reset(sid);
}

/// B1: a LIVE typed record whose session was gone — the promotion's attach
/// created a new one, then the link or Pulse died before its `hattach`:
/// the creation token was recorded BESIDE the live one, so after a reload
/// either incarnation is recognized. The found holder is not the recorded
/// instance: its first hook with the creation token is adopted and
/// recorded. Control: the recorded instance's shell keeps its own token
/// (and the unused creation token is not accepted for it).
#[test]
fn a_live_typed_session_replaced_unseen_is_recognized_after_a_reload() {
    for found in ["new", "old"] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, key) = typed_tab(&core, id, "L1");
        PersistFile {
            v: 1,
            hold_id: Some(Uuid::new_v4()),
            secret: "ab".repeat(32),
            session_live: true,
            typed_host: key.clone(),
            typed_token: "T0".into(),
            nested_tokens: vec!["T0".into()],
            inst: "old".into(),
            owner: Some(id),
            ..Default::default()
        }
        .save(sid);
        promote(&core, id);
        let created = created_token(&core, id);
        let disk = PersistFile::load(sid);
        assert!(disk.session_live, "premise: a live record");
        assert_eq!(disk.typed_token, "T0", "({found}) the live shell's token stays recorded");
        assert_eq!(disk.pending_token, created, "({found}) a creation's token is recorded beside it before the promotion is typed");
        drop(core);
        let core = test_core();
        typed_tab(&core, id, "L2");
        promote(&core, id);
        assert_eq!(created_token(&core, id), created, "({found}) the recorded creation token is reused");
        hattach(&core, id, false, found);
        if found == "new" {
            hook(&core, id, &created, pre_verb(0, 2, "/home/u"));
            assert_eq!(accepted_at(&core, id, &created), Some(1), "the unseen creation's shell is recognized");
            let disk = PersistFile::load(sid);
            assert_eq!((disk.typed_token.as_str(), disk.pending_token.as_str()), (created.as_str(), ""), "and recorded as the session's own");
        } else {
            hook(&core, id, &created, pre_verb(0, 2, "/home/u"));
            assert_eq!(accepted_at(&core, id, &created), None, "control: the recorded instance never ran the creation token");
            hook(&core, id, "T0", pre_verb(0, 2, "/home/u"));
            assert_eq!(accepted_at(&core, id, "T0"), Some(1), "control: the recorded instance's shell keeps its token");
        }
        PersistFile::test_reset(sid);
    }
}

// ───────────────────── item 2: the typed plain-shell fallback ─────────────────────

/// B2 (Astra 2, Neon 1 R9-1): the attach client fell back to a plain shell
/// (no `hattach`): that shell runs the promotion's rc, hooked with the
/// creation token. Its init is ACCEPTED (settled before classification),
/// the input held for the promotion goes to it — only with transport
/// evidence — the runtime ends, and the fallback shell is never promoted
/// again (R9 rejected the init as a spoof: the hold and the promotion flag
/// were left to their timeouts and the shell stayed unhooked).
#[test]
fn a_typed_promotion_that_fell_back_hooks_its_plain_shell() {
    for evidence in [true, false] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, _) = typed_tab(&core, id, "L1");
        PersistFile::test_reset(sid);
        promote(&core, id);
        let created = created_token(&core, id);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.connecting = Some(Instant::now());
            rt.held = b"make\r".to_vec();
            rt.typed_transport = if evidence { live(5) } else { nesthook::Evidence::Unknown };
        }
        let written = capture_writes(&core, id);
        // The holder refused: no `hattach`; the fallback shell's init.
        hook(&core, id, &created, init_verb());
        assert_eq!(accepted_at(&core, id, &created), Some(1), "(evidence {evidence}) the fallback shell's hooks are accepted");
        assert!(core.persist.lock().get(&id).is_none(), "(evidence {evidence}) the runtime ended (and nothing promoted the fallback again)");
        assert!(!typed_promotion_is_pending(id), "the promotion flag is released");
        assert_eq!(text(&written).contains("make"), evidence, "held input goes to the fallback shell only with transport evidence");
        PersistFile::test_reset(sid);
    }
}

// ───────────────────── item 3: the auth secret ─────────────────────

/// A typed runtime of a pwsh tab, its transport evidence `transport`, the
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

/// B3 (Astra 3, Neon 2 N9-2, Opus B R9-2), as revised by R11 B1-3: the
/// secret is typed only into the attach client's pending read — the login
/// shell EXACTLY in front, its transport not known dead — and only for a
/// reader that waits for Pulse's refusal before any fallback (`ack`): a
/// legacy reader (`{}`, R10's `inert`) is never answered. The answer is
/// always the inert line plus its second kill, never submitted.
#[test]
fn the_auth_secret_goes_only_to_the_read_waiting_for_it() {
    type Setup = fn(&Core, Uuid);
    let none: Setup = |_, _| {};
    let deeper: Setup = |c, id| {
        c.blocks.lock().get_mut(&id).map(|s| s.push_nested_token("D2".into()));
    };
    let ack = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;
    // R12 (B1-3, credentials fail closed): the answer is the credential
    // only on POSITIVE transport evidence; an ack reader whose transport is
    // unproven (unobservable, none found yet) gets the REFUSAL (it falls
    // back cleanly); a transport positively gone gets nothing.
    let cases: Vec<(&str, nesthook::Evidence, Setup, &str, &str)> = vec![
        // (case, transport, setup, hauth json, answer)
        ("control", live(5), none, ack, "secret"),
        ("a deeper shell in front", live(5), deeper, ack, "nothing"),
        ("its ssh is gone", nesthook::Evidence::Watched(5, vec![Arc::new(procinfo::dead_watch())]), none, ack, "nothing"),
        ("no ssh found", nesthook::Evidence::Watched(5, Vec::new()), none, ack, "refused"),
        ("unobservable, legacy reader", nesthook::Evidence::Unknown, none, "{}", "nothing"),
        ("unobservable, R10 inert reader", nesthook::Evidence::Unknown, none, r#"{"inert":1,"wait_ms":20000}"#, "nothing"),
        ("observed, legacy reader", live(5), none, "{}", "nothing"),
        ("unobservable, ack reader", nesthook::Evidence::Unknown, none, ack, "refused"),
    ];
    for (case, transport, setup, json, answer) in cases {
        let (core, id, sid, written) = auth_rig(transport);
        setup(&core, id);
        holder(&core, id, "hauth", json);
        let out = text(&written);
        match answer {
            "secret" => {
                assert!(out.starts_with(pulse_hold::verbs::SECRET_PREFIX) && out.as_bytes().ends_with(pulse_hold::verbs::SECRET_INERT_TRAILER), "{case}: answered with the inert line and its second kill: {out:?}");
                assert!(!out.contains('\r') && !out.contains('\n'), "{case}: the inert line never submits: {out:?}");
                assert!(test_auth_answered(&core, id), "{case}");
            }
            "refused" => {
                assert!(out.starts_with(pulse_hold::verbs::NOAUTH_PREFIX) && !out.contains(pulse_hold::verbs::SECRET_PREFIX), "{case}: the refusal, never the secret: {out:?}");
                assert!(!test_auth_answered(&core, id), "{case}");
            }
            _ => {
                assert!(out.is_empty(), "{case}: nothing typed: {out:?}");
                assert!(!test_auth_answered(&core, id), "{case}");
            }
        }
        PersistFile::test_reset(sid);
    }
}
/// B3: a runtime not bound to its spawn yet (generation 0) answers nothing
/// (R9 accepted 0 as any spawn). Control: bound, it answers.
#[test]
fn an_unbound_runtime_answers_no_auth() {
    for gen in [0u64, 4] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, gen);
        let written = capture_writes(&core, id);
        let token = test_htok(&core, id);
        core.on_holder_event(id, 4, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
            token,
            verb: blocks::HookVerb::Holder { verb: "hauth".into(), json: br#"{"ack":1}"#.to_vec() },
            offset_in_chunk: 0,
        });
        assert_eq!(!written.lock().is_empty(), gen != 0, "gen {gen}");
        PersistFile::test_reset(id);
    }
}

/// B3/R11: what a holder's `hauth` announces (pure).
#[test]
fn auth_requests_announce_their_read() {
    assert_eq!(AuthAsk::of(b"{}"), AuthAsk::default());
    assert_eq!(AuthAsk::of(br#"{"inert":1,"wait_ms":8000}"#), AuthAsk::default(), "R10's reader does not wait for a refusal");
    assert_eq!(AuthAsk::of(br#"{"inert":1,"wait_ms":20000,"ack":1}"#), AuthAsk { ack: true, closed: false });
    assert_eq!(AuthAsk::of(br#"{"closed":1,"ack":1}"#), AuthAsk { ack: true, closed: true });
    assert!(!AuthAsk::of(b"garbage").ack);
}
// ───────────────────── item 4: raw held input ─────────────────────

/// B4 (Astra 3, Neon 1 R9-3): input held while a typed session reattached
/// is released only to the shell carrying EXACTLY the token the attach
/// settled at its depth (or one nested inside it) — never the login token
/// or an unused creation token there (R9 accepted any of three).
#[test]
fn typed_held_input_goes_only_to_the_settled_shell() {
    for case in ["settled", "inside it", "login", "creation"] {
        let id = Uuid::new_v4();
        let core = test_core();
        let (sid, key) = typed_tab(&core, id, "L1");
        PersistFile {
            v: 1,
            hold_id: Some(Uuid::new_v4()),
            secret: "ab".repeat(32),
            session_live: true,
            typed_host: key.clone(),
            typed_token: "T0".into(),
            nested_tokens: vec!["T0".into()],
            inst: "o1".into(),
            owner: Some(id),
            ..Default::default()
        }
        .save(sid);
        let epoch = promote(&core, id);
        let created = created_token(&core, id);
        hattach(&core, id, false, "o1");
        let nested: Vec<String> = match case {
            "settled" => vec!["T0".into()],
            "inside it" => vec!["T0".into(), "R2".into()],
            "login" => vec!["L1".into()],
            _ => vec![created],
        };
        if let Some(s) = core.blocks.lock().get_mut(&id) {
            s.restore_tokens_all("OUT".into(), nested, true);
        }
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            assert!(rt.replaying.is_some(), "premise: the replay window holds input");
            rt.held = b"ls\r".to_vec();
            rt.typed_transport = live(5);
        }
        let written = capture_writes(&core, id);
        core.persist_end_replay(id, epoch, "complete");
        let ok = matches!(case, "settled" | "inside it");
        assert_eq!(text(&written).contains("ls"), ok, "{case}: released only to the settled shell's world");
        PersistFile::test_reset(sid);
    }
}

/// B4 (Neon 2 N9-2): an unguarded injection whose transport should be a
/// Win32 ssh but none was found (looked for at the opener's exec hook,
/// before ssh.exe started) has NO evidence: its held input is discarded
/// (R9 read the empty list as alive). Control: a nested shell with no
/// transport of its own (`sudo su` in a Pulse ssh terminal — the spawn is
/// the evidence) gets it. R11: released right after the injection's own
/// payload (the spawn vouches for a nested shell only there — see
/// `r11_b2_tests` for the stand-down).
#[test]
fn held_input_needs_positive_evidence_of_its_transport() {
    for (typed, opener) in [(true, "ssh u@h"), (false, "sudo su")] {
        let core = test_core();
        let id = Uuid::new_v4();
        if typed {
            add_typed_tab(&core, id, opener);
        } else {
            add_ssh_terminal(&core, id);
        }
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![], true);
        core.arm_nesthook(id, opener);
        let ev = core.test_injection_evidence(id).expect("premise: armed");
        match (typed, &ev) {
            (true, nesthook::Evidence::Watched(3, w)) => assert!(w.is_empty(), "premise: no ssh.exe below a test session"),
            (false, nesthook::Evidence::Spawn(3)) => {}
            other => panic!("premise: evidence {other:?}"),
        }
        core.test_enter_reads(id);
        let written = capture_writes(&core, id);
        let held = core.write_user_input(id, b"rm -rf build\r", "test").expect("input");
        assert_eq!(held, nesthook::Delivery::Held, "premise: held in the injection's reads");
        core.test_send_payload(id);
        // R12 (Astra 4): the spawn vouches for the nested shell only once
        // that shell acknowledged its payload (its `init`).
        core.test_ack_init(id);
        core.test_release_acknowledged(id);
        assert_eq!(text(&written).contains("rm -rf build"), !typed, "typed={typed}: released only on positive transport evidence");
    }
}

/// B4: the transport evidence an episode can have (pure).
#[test]
fn transport_evidence_by_family_and_hops() {
    use crate::state::ShellFamily;
    use nesthook::{evidence_kind, EvidenceKind};
    let wsl = ShellFamily::WslShell { distro: None };
    let ssh = ShellFamily::Ssh { host: "h".into() };
    for (fam, hops, kind) in [
        (ShellFamily::Pwsh, vec!["ssh u@h"], EvidenceKind::Watched),
        (ShellFamily::Cmd, vec!["ssh u@h", "sudo su"], EvidenceKind::Watched),
        (ShellFamily::Pwsh, vec!["wsl"], EvidenceKind::Unknown),
        (ShellFamily::Pwsh, vec!["ssh u@h", "ssh other"], EvidenceKind::Unknown),
        (ShellFamily::Pwsh, vec!["sudo su"], EvidenceKind::Unknown),
        (ssh.clone(), vec!["sudo su"], EvidenceKind::Spawn),
        (ssh, vec!["sudo su", "ssh other"], EvidenceKind::Unknown),
        (wsl.clone(), vec!["sudo su"], EvidenceKind::Spawn),
        (wsl, vec!["ssh u@h"], EvidenceKind::Unknown),
    ] {
        assert_eq!(evidence_kind(&fam, &hops), kind, "{fam:?} {hops:?}");
    }
}

/// B4 (Neon 1 R9-3a): a chunk that overflowed the hold of an injection
/// holding NOTHING, with a removal of that injection racing it, is judged on
/// the owner captured with its route: its shell retired — it is discarded
/// (R9 found no entry and wrote it raw into the local shell). Control: the
/// shell still in front — delivered.
///
/// R12 (Astra 5): the injection's reader is typed (its shell parked in the
/// reads), so its removal no longer skips the writer — it waits for it, to
/// give the reads their neutral completion — and the overflow, which holds
/// the writer, finds its injection still there: the payload goes out, and
/// the chunk follows it on the owner's verdict.
#[test]
fn an_overflow_whose_injection_vanished_follows_its_captured_owner() {
    for retired in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_typed_tab(&core, id, "ssh u@h");
        add_session(&core, id, 3);
        add_journal(&core, id);
        core.nested_open.lock().insert(id);
        core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
        core.test_injection_holding(id, 1, b"");
        let written = capture_writes(&core, id);
        let (at, go) = testpoint::pause_for("overflow-routed", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || {
            let mut chunk = vec![b'x'; 70 * 1024];
            chunk.extend_from_slice(b"OVERFLOW-END");
            c2.write_user_input(id, &chunk, "test")
        });
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the overflow was routed (the input holds the writer)");
        let waiting = testpoint::arm_for("remove-writer", id);
        let c3 = core.clone();
        let remover = std::thread::spawn(move || c3.remove_nesthook(id, None));
        waiting.recv_timeout(Duration::from_secs(10)).expect("premise: the removal waits for the writer");
        assert!(core.test_injection(id).is_some(), "a parked reader is not removed behind the writer's back");
        if retired {
            core.blocks.lock().get_mut(&id).map(|s| s.pop_nested_below(0));
        }
        go.send(()).expect("go");
        let _ = join_within(job, 10, "input");
        join_within(remover, 10, "the removal");
        let out = text(&written);
        assert!(out.contains(" #pb:"), "the payload went out ahead of the chunk");
        assert_eq!(out.contains("OVERFLOW-END"), !retired, "retired={retired}: the chunk follows its captured owner");
        assert!(core.test_injection(id).is_none(), "removed after");
    }
}

/// A writer that records each write call separately.
struct Calls(Arc<Mutex<Vec<Vec<u8>>>>);
impl std::io::Write for Calls {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().push(b.to_vec());
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// B4 (Astra 3): the held bytes and the chunk that overflowed the hold are
/// ONE delivery — one verdict after the payload's writes, then one write:
/// no blocking write sits between the verdict and the chunk (R9 wrote the
/// held bytes, then the chunk on the verdict taken before that write).
#[test]
fn held_bytes_and_their_overflow_are_one_delivery() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_typed_tab(&core, id, "ssh u@h");
    add_session(&core, id, 3);
    add_journal(&core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    core.test_injection_holding(id, 1, b"HELD-BYTES\r");
    let calls = Arc::new(Mutex::new(Vec::new()));
    if let Some(s) = core.sessions.lock().get_mut(&id) {
        s.writer = Arc::new(Mutex::new(Box::new(Calls(calls.clone()))));
    }
    let mut chunk = vec![b'x'; 70 * 1024];
    chunk.extend_from_slice(b"OVERFLOW-END");
    let d = core.write_user_input(id, &chunk, "test").expect("input");
    assert_eq!(d, nesthook::Delivery::Written, "delivered");
    let calls = calls.lock();
    assert!(calls.iter().any(|c| String::from_utf8_lossy(c).contains(" #pb:")), "premise: the payload went first");
    let both: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            let s = String::from_utf8_lossy(c);
            s.contains("HELD-BYTES") || s.contains("OVERFLOW-END")
        })
        .map(|(i, _)| i)
        .collect();
    assert_eq!(both.len(), 1, "the held bytes and the chunk are one write: {both:?}");
    let one = String::from_utf8_lossy(&calls[both[0]]).into_owned();
    assert!(one.starts_with("HELD-BYTES\r") && one.ends_with("OVERFLOW-END"), "in order");
}

// ───────────────────── item 5: identity carried to the mutation ─────────────────────

/// B5 (Astra 4): a holder verb trusted for runtime A, landing after A was
/// REPLACED by B, mutates nothing of B — not its exit, kick, mark or
/// attach state, not its expected-exit stamp (R9 used `get_mut(&id)` after
/// the trust check).
#[test]
fn a_holder_verb_never_mutates_the_runtime_that_replaced_its_own() {
    for (verb, json) in [
        ("hexit", r#"{"code":3}"#),
        ("hkick", r#"{"by":"laptop"}"#),
        ("hmark", r#"{"m":7,"idle":true}"#),
        ("hattach", r#"{"v":2,"created":false,"pid":1,"inst":"i9","since_found":false,"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}"#),
    ] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        let token = test_htok(&core, id);
        let (at, go) = testpoint::pause_for("holder-trusted", id);
        let c2 = core.clone();
        let (v, j) = (verb.to_string(), json.as_bytes().to_vec());
        let job = std::thread::spawn(move || {
            c2.on_holder_event(id, 4, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
                token,
                verb: blocks::HookVerb::Holder { verb: v, json: j },
                offset_in_chunk: 0,
            });
        });
        at.recv_timeout(Duration::from_secs(10)).expect("premise: the verb was trusted for runtime A");
        test_install_held(&core, id, 4);
        let b = test_epoch(&core, id);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.replaying = Some(Instant::now());
        }
        go.send(()).expect("go");
        join_within(job, 10, verb);
        let map = core.persist.lock();
        let rt = map.get(&id).expect("B stays");
        assert_eq!(rt.epoch, b, "{verb}: premise: B is the runtime");
        assert!(rt.hexit.is_none() && rt.kicked.is_none(), "{verb}: B's verdict untouched");
        assert!(rt.attached.is_none() && rt.replaying.is_some() && rt.last_mark.is_none(), "{verb}: B's attach and windows untouched");
        assert!(!rt.file.session_live, "{verb}: B's checkpoint untouched");
        drop(map);
        assert!(!core.expected_exits.lock().contains(&id), "{verb}: no exit stamped for B");
        PersistFile::test_reset(id);
    }
}

/// B5: a kill phase's "done", checked against its token, never ends (and
/// never promotes on) a kill phase that replaced it meanwhile (R9 removed
/// whatever phase the id had by then).
#[test]
fn a_kill_acknowledgement_ends_only_its_own_phase() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 7);
    test_begin_kill_phase(id, 7);
    let (tok_a, ep) = KILL_PHASE.lock().as_ref().and_then(|m| m.get(&id)).map(|(t, _, ep)| (t.clone(), ep.clone())).expect("premise: phase A");
    let (at, go) = testpoint::pause_for("kill-ack-checked", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || {
        c2.on_holder_event(id, 7, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
            token: tok_a,
            verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: br#"{"kind":"kill","text":"done"}"#.to_vec() },
            offset_in_chunk: 0,
        });
    });
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's acknowledgement was checked");
    KILL_PHASE.lock().get_or_insert_with(HashMap::new).insert(id, ("b".repeat(16), vec![], ep));
    go.send(()).expect("go");
    join_within(job, 10, "ack");
    let b = KILL_PHASE.lock().as_ref().and_then(|m| m.get(&id)).map(|(t, _, _)| t.clone());
    assert_eq!(b.as_deref(), Some("bbbbbbbbbbbbbbbb"), "phase B stays");
    if let Some(m) = KILL_PHASE.lock().as_mut() {
        m.remove(&id);
    }
    typed_promotion_done(id);
}

/// B5: a typed fallback's settlement ends ITS runtime only: one installed
/// while its input release waited stays (R9 removed whatever runtime the
/// id had).
#[test]
fn a_fallback_settlement_never_removes_its_successor() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, _) = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    promote(&core, id);
    let created = created_token(&core, id);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.connecting = Some(Instant::now());
    }
    let (at, go) = testpoint::pause_for("release-selected", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || hook(&c2, id, &created, init_verb()));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the fallback's release is under way");
    test_install_held(&core, id, 5);
    test_make_typed(&core, id);
    let b = test_epoch(&core, id);
    go.send(()).expect("go");
    join_within(job, 10, "fallback");
    assert_eq!(test_epoch(&core, id), b, "the successor runtime stays");
    PersistFile::test_reset(sid);
}

/// B5: a connect-hold timeout selected for runtime A's CONNECT window,
/// landing after the attach moved A into its REPLAY window, closes nothing
/// (R9 closed the replay window too and dropped what it held: input typed
/// after it bypassed the replay hold).
#[test]
fn a_connect_timeout_never_closes_the_replay_window_that_followed() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 4);
    add_journal(&core, id);
    test_install_held(&core, id, 4);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
        rt.connecting = Some(Instant::now().checked_sub(CONNECT_HOLD_MAX + Duration::from_secs(1)).expect("uptime"));
        rt.held = b"typed\r".to_vec();
    }
    let (at, go) = testpoint::pause_for("connect-timeout-selected", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.pump_persist());
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the connect timeout was selected");
    // The attach lands: the connect window becomes the replay window.
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = Some(false);
        rt.connecting = None;
        rt.replaying = Some(Instant::now());
    }
    go.send(()).expect("go");
    join_within(job, 10, "pump");
    assert!(test_holding(&core, id), "the replay window still holds input");
    assert_eq!(test_held(&core, id), b"typed\r".to_vec(), "what it holds is kept");
    PersistFile::test_reset(id);
}

/// B5: a reattach's history is adopted only into the store of the spawn
/// it was recorded for (its block epoch): a store rotated since is left
/// alone. Control: the same history, the store not rotated — adopted.
#[test]
fn a_reattach_history_joins_only_its_own_spawns_store() {
    for rotated in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        let scratch = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(|| blocks::BlockStore::load(id));
            s.rotate("OUT".into());
            let mut h = s.history_scratch();
            h.open_block_from(blocks::shell_id("OUT"), "make".into(), 10, 1);
            h.on_pre_from(blocks::shell_id("OUT"), Some(0), 2, "/".into(), 20, 2);
            h
        };
        let epoch = test_epoch(&core, id);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.replaying = Some(Instant::now());
            rt.history = Some(HistoryScratch { epoch, store: scratch });
        }
        if rotated {
            if let Some(s) = core.blocks.lock().get_mut(&id) {
                s.rotate("NEW".into());
            }
        }
        core.persist_end_replay(id, epoch, "complete");
        let n = core.blocks.lock().get(&id).map_or(0, |s| s.recs.len());
        assert_eq!(n > 0, !rotated, "rotated={rotated}: adopted only into its own spawn's store");
        PersistFile::test_reset(id);
    }
}

/// An upload of spawn `gen` for the depth-1 shell `T1`, streaming under
/// `tok`, holding `held`, with transport evidence `pids`.
fn put_upload(id: Uuid, gen: u64, tok: &str, held: &[u8], pids: Vec<Arc<procinfo::ProcWatch>>, ago: Duration) {
    let ep = Episode {
        id,
        gen,
        depth: 1,
        token: "T1".into(),
        opener: "ssh u@h".into(),
        program: "ssh".into(),
        args: vec!["u@h".into()],
        key: host_key("ssh", &["u@h".to_string()]),
        login_root: false,
    };
    let started = Instant::now().checked_sub(ago).expect("uptime");
    uploads().insert(id, Upload { tok: tok.into(), ep, phase: UpPhase::Sending("x86_64"), held: held.to_vec(), started, acked: 0, sent: 0, ssh_pids: pids });
}

fn upload_rig(core: &Core, id: Uuid) {
    add_ssh_terminal(core, id);
    add_session(core, id, 7);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).push_nested_token("T1".into());
}

/// B5 (Astra 4): an upload's verification note, checked against upload
/// A's token, landing after A was REPLACED by upload B, never ends B — nor
/// grants B A's `proven` verdict (R9 finished whichever upload the id had).
#[test]
fn an_upload_note_never_finishes_the_upload_that_replaced_its_own() {
    let core = test_core();
    let id = Uuid::new_v4();
    upload_rig(&core, id);
    put_upload(id, 7, "aaaaaaaaaaaaaaaa", b"", Vec::new(), Duration::ZERO);
    let (at, go) = testpoint::pause_for("note-checked", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || {
        c2.on_holder_event(id, 7, HolderAt { abs: 0, alt: false }, &blocks::BlockEvent {
            token: "aaaaaaaaaaaaaaaa".into(),
            verb: blocks::HookVerb::Holder { verb: "hnote".into(), json: br#"{"kind":"up","text":"ok"}"#.to_vec() },
            offset_in_chunk: 0,
        });
    });
    at.recv_timeout(Duration::from_secs(10)).expect("premise: A's note was checked");
    put_upload(id, 7, "bbbbbbbbbbbbbbbb", b"for-B\r", Vec::new(), Duration::ZERO);
    go.send(()).expect("go");
    join_within(job, 10, "note");
    assert_eq!(test_upload_tok(id).as_deref(), Some("bbbbbbbbbbbbbbbb"), "upload B goes on");
    assert!(test_last_finish(id).is_none(), "nothing was finished (or credited) for B");
    test_end_upload(id);
}

/// A writer that fails every write carrying the upload's end line.
struct FailEnd(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for FailEnd {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        if String::from_utf8_lossy(b).contains(bootstrap::INBAND_END) {
            return Err(std::io::Error::other("injected: the end line could not be written"));
        }
        self.0.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// B5 (Astra 4): the UNBLOCKING end of an upload — an overdue one, ended
/// exactly as the production timer ends it — writes the real end line
/// (observed), then the held bytes on positive transport evidence. When the
/// end line cannot be written, the held bytes are NOT released (the stream
/// may still be reading the tty; R9 ignored that write's result).
#[test]
fn an_overdue_upload_releases_held_input_only_after_its_end_line() {
    for fail in [false, true] {
        let core = test_core();
        let id = Uuid::new_v4();
        upload_rig(&core, id);
        // (Not backdated: the upload table is process-wide, and another
        // test's timer must not end this one. The call is the timer's own.)
        let tok = "cccccccccccccccc";
        put_upload(id, 7, tok, b"rm -rf build\r", vec![Arc::new(procinfo::ProcWatch::new(std::process::id()))], Duration::ZERO);
        let out = Arc::new(Mutex::new(Vec::new()));
        let w: Box<dyn std::io::Write + Send> = if fail { Box::new(FailEnd(out.clone())) } else { Box::new(Calls2(out.clone())) };
        if let Some(s) = core.sessions.lock().get_mut(&id) {
            s.writer = Arc::new(Mutex::new(w));
        }
        core.inband_finish(id, tok, "the upload took too long", true, true);
        let got = text(&out);
        let end = format!("\r{}{}\r", bootstrap::INBAND_END, bootstrap::INBAND_TAIL);
        let last = test_last_finish(id);
        assert_eq!(last.map(|l| (l.0, l.1)), Some((UpOwner::Owns, 13)), "fail={fail}: premise: it ended holding the bytes, its shell in front");
        if fail {
            assert!(!got.contains("rm -rf build"), "no held byte after a failed end line: {got:?}");
            assert_eq!(last.map(|l| l.2), Some(false));
        } else {
            assert_eq!(got, format!("{end}rm -rf build\r"), "the end line, then the held bytes");
            assert_eq!(last.map(|l| l.2), Some(true));
        }
    }
}

/// A writer that records everything (as `capture_writes`' does).
struct Calls2(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Calls2 {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// B5 (Astra 4): an injection's removal that waited for the writer removes
/// the entry it identified — never one armed under the id meanwhile, whose
/// held bytes are another injection's (R9 looked the id up again).
#[test]
fn a_removal_that_waited_for_the_writer_removes_only_its_own_injection() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_typed_tab(&core, id, "ssh u@h");
    add_session(&core, id, 3);
    add_journal(&core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec!["T1".into()], true);
    core.test_injection_holding(id, 1, b"for-A\r");
    let written = capture_writes(&core, id);
    let (at, go) = testpoint::pause_for("remove-writer", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || c2.remove_nesthook(id, Some("test stand-down")));
    at.recv_timeout(Duration::from_secs(10)).expect("premise: the removal identified A and waits for the writer");
    let b = core.test_replace_injection(id, b"for-B\r");
    go.send(()).expect("go");
    join_within(job, 10, "remove");
    assert_eq!(core.test_injection(id), Some((b, b"for-B\r".to_vec())), "B and what it holds stay");
    assert!(!text(&written).contains("for-B"), "B's held bytes were not released by A's removal");
}

// ───────────────────── item 6: the retirement capture ─────────────────────

/// B6 (Neon 2 N9-3): a typed episode's retirement (the LOCAL prompt back)
/// captures the held shells' verification read WITH their tokens, before
/// the store retires both: the held shell that authenticated a hook stays
/// verified on disk (R9 re-read the store after the pop: always nothing).
#[test]
fn a_typed_retirement_keeps_the_verification_it_retires() {
    let id = Uuid::new_v4();
    let core = test_core();
    let (sid, key) = typed_tab(&core, id, "L1");
    PersistFile {
        v: 1,
        hold_id: Some(Uuid::new_v4()),
        secret: "ab".repeat(32),
        session_live: true,
        typed_host: key.clone(),
        typed_token: "T0".into(),
        nested_tokens: vec!["T0".into()],
        inst: "o1".into(),
        owner: Some(id),
        ..Default::default()
    }
    .save(sid);
    let epoch = promote(&core, id);
    hattach(&core, id, false, "o1");
    core.persist_end_replay(id, epoch, "complete");
    // The held shell's own hook was classified: verified in the live store
    // — not in the checkpoint yet. (Every hook's sync commits it right
    // after its classification; before R10's merge (D) a legacy restore
    // credited the store alone. The state is the live store ahead of the
    // checkpoint, whatever put it there.)
    assert!(core.blocks.lock().get_mut(&id).and_then(|s| s.classify_token("T0")).is_some(), "premise: its hook is accepted");
    assert!(core.blocks.lock().get(&id).is_some_and(|s| s.subtree_verified(1)), "premise: its hook verified it");
    assert!(!test_file(&core, id).verified_tokens.contains(&"T0".to_string()), "premise: not in the checkpoint yet");
    // The link dies: the local shell's prompt comes back.
    hook(&core, id, "OUT", pre_verb(255, 9, "C:\\"));
    assert!(core.persist.lock().get(&id).is_none(), "premise: the typed episode retired");
    let disk = PersistFile::load(sid);
    assert_eq!(disk.verified_tokens, vec!["T0".to_string()], "the retired shell's verification is kept");
    assert!(disk.hooks_verified);
    PersistFile::test_reset(sid);
}
