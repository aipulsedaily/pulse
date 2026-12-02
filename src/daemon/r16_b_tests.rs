//! Round 16, section B: the multi-candidate reattach (B1), the delete
//! tombstone (B2), End against an authorized credential and the attach
//! settlement (B3), kill identity end to end (B4), one capability grammar
//! (B5), the old sidecar after an identity change (B6), the cold journal
//! and the session generation behind splice and append (B7), and update
//! safety. Production paths; interleavings forced with testpoint barriers
//! (never a sleep); every negative assertion has a witness that the
//! competing worker reached the contested point; each test fails when the
//! fix it pins is reverted (mutations: `scratchpad/r16-b.md`).
//!
//! A child of `persist` (registered there), like `r15_b_tests`.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, capture_writes, join_within, test_core};
use crate::daemon::{blocks, remote_probe, testpoint, Core};
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{channel, Receiver, Sender};

const T: Duration = Duration::from_secs(10);
const ACK: &str = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;

// ───────────────────────────── rig ─────────────────────────────

fn holder_at(core: &Core, id: Uuid, gen: u64, abs: u64, verb: &str, json: &str) {
    core.on_holder_event(id, gen, HolderAt { abs, alt: false }, &blocks::BlockEvent {
        token: test_htok(core, id),
        verb: blocks::HookVerb::Holder { verb: verb.into(), json: json.as_bytes().to_vec() },
        offset_in_chunk: 0,
    });
}

fn attach_json(created: bool, inst: &str, since_found: bool) -> String {
    format!(
        r#"{{"v":2,"created":{created},"pid":1,"inst":"{inst}","since_found":{since_found},"since_bytes":0,"hooks":0,"gap":false,"alt":false,"cols":80,"rows":24,"build_ms":0,"persist":"","build":"","complete":true}}"#
    )
}

fn live_file(sid: Uuid, inst: &str) -> PersistFile {
    PersistFile { v: 1, hold_id: Some(sid), session_live: true, inst: inst.into(), secret: "ab".repeat(32), ..Default::default() }
}

fn text(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock()).into_owned()
}

/// A Pulse ssh terminal of its own destination (`u@<id>`), the current
/// holder build verified for that host (no delivery is due).
fn ssh_tab(core: &Core, id: Uuid) -> (String, Vec<String>) {
    add_ssh_terminal(core, id);
    let dest = format!("u@{}", id.simple());
    let args = vec![dest.clone()];
    core.state.lock().terminal_mut(id).expect("meta").args = args.clone();
    assert!(test_host_ok("ssh", &args), "no embedded holder in this test build: run scripts/build-holder.ps1");
    (dest, args)
}

fn meta_of(core: &Core, id: Uuid) -> TerminalMeta {
    core.state.lock().terminal(id).cloned().expect("meta")
}

/// A token-checked prompt hook (`pre`) of the shell carrying `token`.
fn prompt_hook(core: &Core, id: Uuid, token: &str) {
    core.on_block_event(id, 0, blocks::BlockEvent {
        token: token.into(),
        verb: blocks::HookVerb::Pre { exit: Some(0), n: 1, cwd: "/home/u".into(), native: None },
        offset_in_chunk: 0,
    });
}

/// The host side of the side lane (the holder's contract): at most one
/// session runs under `running` (id, instance). Listings print it (plus
/// `extra` raw lines); a kill reaches the holder only through the
/// capability gate in the body, and is answered as the holder would:
/// `ended`+`killed`, `replaced` (rc 5), `absent`. `fail_kills`: that many
/// kills fail transiently first (`error`, rc 3). `gate`: the next kill
/// waits there (reached, go) — the side lane is busy meanwhile.
#[derive(Default)]
struct Host {
    running: Mutex<Option<(Uuid, String)>>,
    extra: Mutex<Vec<String>>,
    kills: Mutex<Vec<String>>,
    ended: Mutex<Vec<String>>,
    listings: AtomicUsize,
    fail_kills: AtomicUsize,
    gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

fn host_lane(h: Arc<Host>) -> impl FnMut(&str) -> (i32, String) + Send + 'static {
    move |body: &str| {
        if body.contains(LS_MARK) {
            h.listings.fetch_add(1, Ordering::SeqCst);
            let mut out = format!("{LS_MARK}\n");
            if let Some((sid, inst)) = h.running.lock().clone() {
                out.push_str(&format!("{{\"id\":\"{sid}\",\"inst\":\"{inst}\",\"attached\":false,\"fg_shell\":true}}\n"));
            }
            for l in h.extra.lock().iter() {
                out.push_str(l);
                out.push('\n');
            }
            return (0, out);
        }
        let Some(rest) = body.split("kill --id ").nth(1).and_then(|r| r.split(';').next()) else {
            // Anything else (a delivery's checks): not a holder of ours.
            return (1, String::new());
        };
        assert!(body.contains(&format!("if {SH_CAP_FN} \"$__pv\" {KILL_INST_CAP}; then")), "every kill is behind the capability gate");
        h.kills.lock().push(rest.trim().to_string());
        let gate = h.gate.lock().take();
        if let Some((reached, go)) = gate {
            let _ = reached.send(());
            let _ = go.recv();
        }
        let mut words = rest.split_whitespace();
        let id = words.next().and_then(|w| Uuid::parse_str(w).ok()).expect("a kill names its session");
        let expect = match (words.next(), words.next()) {
            (Some("--inst"), Some(i)) => i.to_string(),
            _ => panic!("an unqualified kill was sent: {rest}"),
        };
        if h.fail_kills.load(Ordering::SeqCst) > 0 {
            h.fail_kills.fetch_sub(1, Ordering::SeqCst);
            return (3, format!("error {id}: the link dropped\n"));
        }
        let mut running = h.running.lock();
        let Some((sid, inst)) = running.clone().filter(|(s, _)| *s == id) else { return (0, format!("absent {id}\n")) };
        if expect != inst {
            return (5, format!("replaced {sid} {inst}\n"));
        }
        h.ended.lock().push(inst.clone());
        *running = None;
        (0, format!("ended {sid} {inst}\nkilled {sid}\n"))
    }
}

fn host_for(dest: &str, running: Option<(Uuid, &str)>) -> Arc<Host> {
    let h = Arc::new(Host { running: Mutex::new(running.map(|(s, i)| (s, i.to_string()))), ..Default::default() });
    test_side_lane(dest, host_lane(h.clone()));
    h
}

/// The queue entries of remote session `sid`: (instance, tries).
fn queued(sid: Uuid) -> Vec<(String, u32)> {
    let _g = PENDING_LOCK.lock();
    let mut v: Vec<(String, u32)> = pending_load().into_iter().filter(|p| p.id == sid).map(|p| (p.inst, p.tries)).collect();
    v.sort();
    v
}

/// Make every queued entry of `sid` due now.
fn make_due(sid: Uuid) {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    for p in v.iter_mut().filter(|p| p.id == sid) {
        p.next_ms = 0;
    }
    pending_save(&v);
}

/// Remove every queued entry of `sid` (cleanup).
fn unqueue(sid: Uuid) {
    let _g = PENDING_LOCK.lock();
    let mut v = pending_load();
    v.retain(|p| p.id != sid);
    pending_save(&v);
}

// ───────────────── B1: the multi-candidate reattach ─────────────────

/// B1 (Neon 1 F2, Neon 2 N15-1, Astra 3): launch 1 records its creation
/// token T1 and fails before creating; launch 2 reuses the unsettled
/// incarnation and CREATES its holder with T2, then dies before `hattach`;
/// launch 3 reattaches it (`created:false`) — the settle assumes T1 and
/// keeps T2 unresolved. The found shell speaks with T2: its hook is
/// accepted (the store's outer scope is T2) and the record on disk names
/// T2 as the outer token, T1 retired. "restart": a daemon restart between
/// the settle and the hook (launch 4 reattaches the same instance). Control
/// "assumed-spoke": T1 speaks — T2 is retired. R15's swap read a staging the
/// settle had already consumed (dead code): every hook of the T2 shell was
/// rejected, and the settle cleared T2 from the record.
#[test]
fn a_second_attach_candidate_speaking_is_accepted_with_and_without_a_restart() {
    for leg in ["no-restart", "restart", "assumed-spoke"] {
        let id = Uuid::new_v4();
        let core = test_core();
        ssh_tab(&core, id);
        add_journal(&core, id);
        add_session(&core, id, 1);
        let meta = meta_of(&core, id);
        let t1 = core.persist_plan(id, &meta).expect("held").rc_token;
        let p2 = core.persist_plan(id, &meta).expect("held");
        let t2 = p2.rc_token.clone();
        assert!(p2.reused_pending && p2.attach_tokens == vec![t1.clone()], "({leg}) premise: launch 2 reuses the unsettled incarnation");
        let mut p3 = core.persist_plan(id, &meta).expect("held");
        assert_eq!(p3.attach_tokens, vec![t1.clone(), t2.clone()], "({leg}) premise: both earlier creation tokens are candidates");
        p3.staged.rotation = Some((p3.rc_token.clone(), 0));
        core.persist_install(id, 1, p3, 0);
        holder_at(&core, id, 1, 0, "hattach", &attach_json(false, "i3", true));
        assert_eq!(test_attached(&core, id), Some(false), "({leg}) premise: the reattach settled");
        let disk = PersistFile::load(id);
        assert_eq!((disk.outer_token.clone(), disk.pending_alts.clone()), (t1.clone(), vec![t2.clone()]), "({leg}) premise: T1 assumed, T2 kept unresolved on disk");
        let core = if leg == "restart" {
            drop(core);
            let core = test_core();
            ssh_tab(&core, id);
            add_journal(&core, id);
            add_session(&core, id, 1);
            let mut p4 = core.persist_plan(id, &meta_of(&core, id)).expect("held");
            assert!(p4.expect_reattach && p4.attach_tokens == vec![t2.clone()], "premise: after the restart the record still offers T2: {:?}", p4.attach_tokens);
            p4.staged.rotation = Some((p4.rc_token.clone(), 0));
            core.persist_install(id, 1, p4, 0);
            holder_at(&core, id, 1, 0, "hattach", &attach_json(false, "i3", true));
            assert_eq!(test_attached(&core, id), Some(false), "premise: the reattach after the restart settled");
            core
        } else {
            core
        };
        let (speaker, other) = if leg == "assumed-spoke" { (t1.clone(), t2.clone()) } else { (t2.clone(), t1.clone()) };
        prompt_hook(&core, id, &speaker);
        let store = core.blocks.lock().get(&id).map(|s| (s.tokens().0, s.scope_of(&speaker).is_some(), s.any_verified()));
        assert_eq!(store, Some((speaker.clone(), true, true)), "({leg}) the found shell's hook is accepted");
        let disk = PersistFile::load(id);
        assert_eq!(disk.outer_token, speaker, "({leg}) the record names the shell's own token: {disk:?}");
        assert!(disk.pending_alts.is_empty() && disk.retired_tokens.contains(&other), "({leg}) the other candidate is retired durably: {disk:?}");
        PersistFile::delete(id);
    }
}

// ───────────────── B2: the delete tombstone ─────────────────

/// B2 (Neon 1 F3, Neon 2 N15-2, Astra 5): a FIRST launch (no record yet)
/// paused after its decision (`plan-decided`) while the terminal is
/// DELETED through the real `delete_terminal_inner`. The plan must abort,
/// and no checkpoint is ever written for the deleted terminal. WITNESS:
/// the plan reached its commit. R15 deleted only a file that existed: no
/// tombstone, and the plan recorded a fresh incarnation (and spawned).
#[test]
fn a_first_launch_deleted_at_plan_decided_never_records_a_checkpoint() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let meta = meta_of(&core, id);
    assert!(!test_checkpoint_path(id).exists(), "premise: a first launch (no record yet)");
    let (at, go) = testpoint::pause_for("plan-decided", id);
    let c2 = core.clone();
    let plan = std::thread::spawn(move || c2.persist_plan(id, &meta).map(|p| p.spawn.id));
    at.recv_timeout(T).expect("premise: the plan decided on genuine absence");
    core.delete_terminal_inner(id);
    go.send(()).expect("go");
    let res = join_within(plan, 10, "the plan");
    assert!(testpoint::trace_for(id).contains(&"checkpoint-commit"), "witness: the plan reached its commit");
    assert!(res.is_none(), "no held launch for a deleted terminal: {res:?}");
    assert!(!test_checkpoint_path(id).exists(), "no checkpoint is written for the deleted terminal");
}

/// B2 (Astra 5): Delete paused right after its record step
/// (`end-remote-recorded`) — the runtime is still installed (its
/// `persist_retire` has not run). A checkpoint job minted NOW from that
/// runtime (a hook's sync, a mark) never writes the deleted record back.
/// R15 refused only jobs minted BEFORE the delete.
#[test]
fn a_save_minted_between_end_remote_and_retire_never_writes_the_deleted_record() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (dest, _) = ssh_tab(&core, id);
    host_for(&dest, None);
    add_session(&core, id, 4);
    test_install_held(&core, id, 4);
    let first = SaveJob::of(id, core.persist.lock().get(&id).expect("rt"));
    assert!(first.write().is_ok() && test_checkpoint_path(id).exists(), "premise: the runtime's record is on disk");
    let (at, go) = testpoint::pause_for("end-remote-recorded", id);
    let c2 = core.clone();
    let del = std::thread::spawn(move || c2.delete_terminal_inner(id));
    at.recv_timeout(T).expect("premise: Delete recorded the end");
    assert!(!test_checkpoint_path(id).exists(), "premise: the record was removed");
    assert!(core.persist.lock().contains_key(&id), "premise: the runtime is still installed");
    let late = SaveJob::of(id, core.persist.lock().get(&id).expect("rt"));
    let res = core.persist_run(late);
    go.send(()).expect("go");
    join_within(del, 10, "the delete");
    assert!(res.is_err(), "a job minted after the delete is not a success");
    assert!(!test_checkpoint_path(id).exists(), "the deleted record was written back");
}

/// B2 (Astra 5): the record is held open WITHOUT delete sharing (a backup
/// or a scanner) while the terminal is deleted. The removal fails: the
/// record is still DELETED — no versioned read accepts its bytes, no plain
/// read either, no change is written — and the removal is RETRIED: still
/// held, kept; released, removed. R15 ignored the failure and asked the
/// tombstone only when the file was absent.
#[test]
fn a_checkpoint_held_without_delete_sharing_stays_deleted_and_is_removed_by_the_retry() {
    use std::os::windows::fs::OpenOptionsExt;
    let core = test_core();
    let id = Uuid::new_v4();
    let (dest, _) = ssh_tab(&core, id);
    host_for(&dest, None);
    live_file(Uuid::new_v4(), "a1").save(id);
    let path = test_checkpoint_path(id);
    let deadline = Instant::now() + T;
    let handle = loop {
        // FILE_SHARE_READ | FILE_SHARE_WRITE: no delete sharing.
        match std::fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&path) {
            Ok(f) => break f,
            Err(e) if e.raw_os_error() == Some(32) && Instant::now() < deadline => std::thread::yield_now(),
            Err(e) => panic!("premise: the checkpoint is held: {e}"),
        }
    };
    core.persist_end_remote(id, true);
    assert!(path.exists(), "premise: the removal failed (the handle denies delete sharing)");
    assert!(matches!(PersistFile::load_versioned(id), Err(LoadErr::Deleted)), "the tombstone is asked before the bytes");
    assert_eq!(PersistFile::load(id), PersistFile::default(), "a plain read sees no record");
    assert!(!PersistFile::update_now(id, |f| {
        f.linger_explained = true;
        true
    })
    .expect("no error"), "no change is written to a deleted record");
    PersistFile::delete_retry();
    assert!(path.exists(), "still held: kept for the next retry");
    drop(handle);
    PersistFile::delete_retry();
    assert!(!path.exists(), "the retry removed it");
}

// ───────────────── B3: End against the credential and the settle ─────────────────

/// B3 (Astra 4): S1 runs instance a1; a launch plans its reattach and is
/// installed. "auth-decided": the credential is DECIDED, and the End of S1
/// commits before it is written; "holder-trusted": the credential was
/// answered, the holder's `hattach` is trusted, and the End commits before
/// the settle. Either way the End's kill of a1 has landed and the holder,
/// whose authorized command still carries `--create`, CREATED b2 under
/// S1. The settle must not undo the End: the record stays ended and b2 —
/// the revoked launch's creation — is ended by a kill qualified with b2.
/// WITNESS: `attach-revoked`, the kill's own completion. Control: no End —
/// b2 is settled live. R15 checked the authorization only at the
/// credential read: the buffered `hattach` named the ended session live.
#[test]
fn an_end_after_the_credential_decision_is_never_undone_by_the_attach() {
    for leg in ["auth-decided", "holder-trusted", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = host_for(&dest, Some((s1, "a1")));
        live_file(s1, "a1").save(id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        let written = capture_writes(&core, id);
        let mut p = core.persist_plan(id, &meta_of(&core, id)).expect("held");
        assert!(p.expect_reattach && p.spawn.id == s1, "({leg}) premise: the plan reattaches S1");
        p.staged.rotation = Some((p.rc_token.clone(), 0));
        core.persist_install(id, 4, p, 0);
        let end = |core: &Core| {
            let ids = core.remote_end_identities(s1);
            core.persist_remote_ended(s1, &ids);
        };
        if leg == "auth-decided" {
            let (at, go) = testpoint::pause_for("auth-decided", id);
            let c2 = core.clone();
            let h = std::thread::spawn(move || holder_at(&c2, id, 4, 0, "hauth", ACK));
            at.recv_timeout(T).expect("premise: the credential was decided");
            end(&core);
            go.send(()).expect("go");
            join_within(h, 10, "the credential read");
        } else {
            holder_at(&core, id, 4, 0, "hauth", ACK);
        }
        assert!(text(&written).starts_with(pulse_hold::verbs::SECRET_PREFIX), "({leg}) premise: the credential was written");
        // The End's kill of a1 landed; the holder found no session and
        // created b2 under S1.
        *host.running.lock() = Some((s1, "b2".into()));
        let done = testpoint::arm_for("end-remote-done", s1);
        if leg == "holder-trusted" {
            let (at, go) = testpoint::pause_for("holder-trusted", id);
            let c2 = core.clone();
            let h = std::thread::spawn(move || holder_at(&c2, id, 4, 0, "hattach", &attach_json(true, "b2", false)));
            at.recv_timeout(T).expect("premise: the hattach was trusted");
            end(&core);
            go.send(()).expect("go");
            join_within(h, 10, "the attach");
        } else {
            holder_at(&core, id, 4, 0, "hattach", &attach_json(true, "b2", false));
        }
        assert_eq!(test_attached(&core, id), Some(true), "({leg}) premise: the attach was processed");
        let disk = PersistFile::load(id);
        if leg == "control" {
            assert!(disk.session_live && disk.inst == "b2", "control: settled live: {disk:?}");
            assert!(host.kills.lock().is_empty(), "control: nothing ended");
        } else {
            assert!(testpoint::trace_for(id).contains(&"attach-revoked"), "({leg}) witness: the settle found the revocation");
            assert!(!disk.session_live && !disk.pending, "({leg}) the End is never undone: {disk:?}");
            done.recv_timeout(T).expect("witness: the created session's kill ran");
            assert_eq!(*host.ended.lock(), vec!["b2".to_string()], "({leg}) the revoked launch's creation is ended");
            assert!(host.kills.lock().iter().all(|k| k.ends_with("--inst b2")), "({leg}) qualified with b2: {:?}", host.kills.lock());
        }
        PersistFile::delete(id);
    }
}

/// B3 (Astra 4): the pipe lane captured runtime A's secret and is
/// connecting (blocking, paused at `pipe-hello-captured`) when the
/// terminal is relaunched — runtime B installed. The holder then reports
/// the session ENDED: that outcome belongs to A's operation and never
/// touches B. Control: no relaunch — A is marked ended. R15 applied the
/// outcome by terminal id. (The stand-in "ssh" is a local `cmd.exe` that
/// prints the holder's READY and EXIT frames; no network.)
#[test]
fn a_pipe_lane_outcome_settles_only_the_runtime_whose_secret_it_carried() {
    for relaunched in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        add_session(&core, id, 4);
        test_install_held(&core, id, 4);
        let ea = test_epoch(&core, id);
        let frames = std::env::temp_dir().join(format!("pulse-r16b-pipe-{}.bin", id.simple()));
        let mut bytes = pulse_hold::wire::pipe::frame(pulse_hold::wire::pipe::READY, b"{}");
        bytes.extend(pulse_hold::wire::pipe::frame(pulse_hold::wire::pipe::EXIT, br#"{"code":0}"#));
        std::fs::write(&frames, &bytes).expect("frames");
        let held = bootstrap::HeldSpawn { id, htok: "0123456789abcdef".into(), since: None, hashes: vec![], reap_days: 0 };
        let size = portable_pty::PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
        let args: Vec<String> = vec!["/d".into(), "/c".into(), "type".into(), frames.to_string_lossy().into_owned(), "&".into(), "set".into(), "/p".into(), "x=".into()];
        let (at, go) = testpoint::pause_for("pipe-hello-captured", id);
        let c2 = core.clone();
        let h = std::thread::spawn(move || c2.pipe_lane_connect(id, "cmd.exe", &args, Some(&held), size).is_some());
        at.recv_timeout(T).expect("premise: A's secret was captured");
        if relaunched {
            test_install_held(&core, id, 4);
        }
        let eb = test_epoch(&core, id);
        assert_eq!(eb != ea, relaunched, "premise");
        go.send(()).expect("go");
        let finished = join_within(h, 30, "the pipe connect");
        assert!(finished, "premise: the lane reported the session ended");
        let hexit = core.persist.lock().get(&id).map(|r| (r.epoch, r.hexit));
        if relaunched {
            assert_eq!(hexit, Some((eb, None)), "B is not ended by A's outcome");
        } else {
            assert_eq!(hexit, Some((ea, Some(0))), "control: A is marked ended");
        }
        let _ = std::fs::remove_file(&frames);
        PersistFile::delete(id);
    }
}

// ───────────────── B4: kill identity end to end ─────────────────

/// B4 (Astra 6): an ordinary Kill loads S1's record (instance a1) and is
/// paused there (`end-remote-loaded`); a reconnect finds a1 gone and
/// CREATES b2 under S1, recording it. The Kill's local commit compares the
/// instance it observed: b2's record is not ended (and its qualified kill
/// for a1 leaves b2 running). WITNESS: the kill ran. Control: no
/// replacement — S1 is recorded ended. R15 compared `hold_id` only.
#[test]
fn a_kill_never_ends_the_record_of_a_replacement_written_after_its_load() {
    let _q = TEST_QUEUE_LOCK.lock();
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = host_for(&dest, Some((s1, "a1")));
        live_file(s1, "a1").save(id);
        let (at, go) = testpoint::pause_for("end-remote-loaded", id);
        let done = testpoint::arm_for("end-remote-done", s1);
        let c2 = core.clone();
        let k = std::thread::spawn(move || c2.persist_end_remote(id, false));
        at.recv_timeout(T).expect("premise: the Kill loaded S1 as a1");
        if replaced {
            *host.running.lock() = Some((s1, "b2".into()));
            assert!(PersistFile::update_now(id, |f| {
                f.inst = "b2".into();
                true
            })
            .expect("premise: the replacement was recorded"));
        }
        go.send(()).expect("go");
        join_within(k, 10, "the Kill");
        done.recv_timeout(T).expect("witness: the kill ran");
        let disk = PersistFile::load(id);
        if replaced {
            assert!(disk.session_live && disk.inst == "b2", "the replacement's record is not ended locally: {disk:?}");
            assert_eq!(host.running.lock().clone(), Some((s1, "b2".to_string())), "and b2 runs");
        } else {
            assert!(!disk.session_live, "control: ended: {disk:?}");
            assert_eq!(*host.ended.lock(), vec!["a1".to_string()]);
        }
        unqueue(s1);
        PersistFile::delete(id);
    }
}

/// B4 (Astra 6): a queued kill of S1 instance a1 is dispatched by the pump
/// and is on its way (the side lane paused inside it) when "replaced": the
/// kill of a REPLACEMENT b2 under the same id is queued — a1's (failed)
/// outcome is merged into a1's entry only, b2's entry stays exactly as
/// queued; "requeued": a1's kill is queued AGAIN (a new revision) — the
/// dispatched revision's outcome never overwrites it. Control: nothing
/// meanwhile. R15 de-duplicated by id (b2's add dropped a1) and merged by
/// id (a1's outcome overwrote b2's entry — its kill lost — or the newer
/// entry).
#[test]
fn a_queued_kills_outcome_never_touches_a_newer_entry_of_the_same_session() {
    let _q = TEST_QUEUE_LOCK.lock();
    for leg in ["replaced", "requeued", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, args) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = host_for(&dest, Some((s1, "b2")));
        host.fail_kills.store(1, Ordering::SeqCst);
        let target = |inst: &str| KillTarget { sid: s1, inst: inst.into(), file: PersistFile::default(), program: "ssh".into(), args: args.clone(), typed: None };
        pending_kill_add(&target("a1"), &[], false);
        make_due(s1);
        let (reached_tx, reached) = channel();
        let (go, go_rx) = channel();
        *host.gate.lock() = Some((reached_tx, go_rx));
        let pump = std::thread::spawn(|| pending_pump_run(pending_kill_run));
        reached.recv_timeout(T).expect("premise: a1's kill is on its way");
        match leg {
            "replaced" => {
                pending_kill_add(&target("b2"), &[], false);
            }
            "requeued" => {
                pending_kill_add(&target("a1"), &[], false);
            }
            _ => {}
        }
        go.send(()).expect("go");
        join_within(pump, 30, "the pump");
        assert!(host.kills.lock().iter().any(|k| k.ends_with("--inst a1")), "witness: a1's kill ran");
        let want: Vec<(String, u32)> = match leg {
            "replaced" => vec![("a1".into(), 1), ("b2".into(), 0)],
            "requeued" => vec![("a1".into(), 0)],
            _ => vec![("a1".into(), 1)],
        };
        assert_eq!(queued(s1), want, "({leg}) each entry keeps its own identity, revision and outcome");
        unqueue(s1);
    }
}

/// B4 (Astra 6): the Kill of an unsettled creation (its instance never
/// learned) lists the host — a1 — and its kill fails transiently. The
/// resolved instance was QUEUED before the kill (`kill-inst-queued`): the
/// retry is for a1 exactly — with a replacement b2 running by then, it
/// finds a1 gone and leaves b2 alone. Control: a1 still runs — the retry
/// ends it. R15 queued the empty instance and the retry's fresh listing
/// targeted b2.
#[test]
fn an_unsettled_creations_kill_retries_the_instance_its_first_listing_found() {
    let _q = TEST_QUEUE_LOCK.lock();
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = host_for(&dest, Some((s1, "a1")));
        host.fail_kills.store(1, Ordering::SeqCst);
        PersistFile { v: 1, hold_id: Some(s1), pending: true, pending_token: "P1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
        let done = testpoint::arm_for("end-remote-done", s1);
        core.persist_end_remote(id, false);
        done.recv_timeout(T).expect("witness: the immediate kill ran");
        assert!(testpoint::trace_for(s1).contains(&"kill-inst-queued"), "witness: the resolved instance was queued before the kill");
        assert_eq!(queued(s1), vec![("a1".to_string(), 0)], "the retry is queued for a1");
        if replaced {
            *host.running.lock() = Some((s1, "b2".into()));
        }
        make_due(s1);
        pending_pump_run(pending_kill_run);
        if replaced {
            assert!(host.ended.lock().is_empty(), "b2 is never ended by a1's retry: {:?}", host.ended.lock());
            assert_eq!(host.running.lock().clone(), Some((s1, "b2".to_string())));
        } else {
            assert_eq!(*host.ended.lock(), vec!["a1".to_string()], "control: the retry ended a1");
        }
        assert!(host.kills.lock().iter().all(|k| k.ends_with("--inst a1")), "every kill was for a1: {:?}", host.kills.lock());
        assert!(queued(s1).is_empty(), "done");
        PersistFile::delete(id);
    }
}

/// B4 (Astra 6; the contract with section A): the WHOLE listing is
/// validated before the target is matched — an `incomplete` record, a
/// lock-only (being-created) id `{"id":…,"unknown":true}` or an unreadable
/// line beside the target fails closed. Through production: the Kill of an
/// unsettled creation whose listing carries the target beside such a line
/// sends NO kill (it stays queued). Control: a complete listing. R15
/// returned the matching instance before asking.
#[test]
fn a_listing_is_validated_whole_before_the_target_is_matched() {
    let _q = TEST_QUEUE_LOCK.lock();
    let sid = Uuid::new_v4();
    let other = Uuid::new_v4();
    let target = format!(r#"{{"id":"{sid}","inst":"a1","attached":false}}"#);
    assert_eq!(listed_sid(std::slice::from_ref(&target), sid), Listed::Inst("a1".into()), "control");
    let lock_only = format!(r#"{{"id":"{other}","unknown":true}}"#);
    let bad = [r#"{"incomplete":"a session dir could not be read"}"#, lock_only.as_str(), "garbage"];
    for extra in bad {
        assert!(matches!(listed_sid(&[target.clone(), extra.to_string()], sid), Listed::Unknown(_)), "{extra}: after the target");
        assert!(matches!(listed_sid(&[extra.to_string(), target.clone()], sid), Listed::Unknown(_)), "{extra}: before the target");
    }
    for extra in [Some(bad[0]), Some(bad[1]), None] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = host_for(&dest, Some((s1, "a1")));
        if let Some(e) = extra {
            host.extra.lock().push(e.to_string());
        }
        PersistFile { v: 1, hold_id: Some(s1), pending: true, pending_token: "P1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
        let done = testpoint::arm_for("end-remote-done", s1);
        core.persist_end_remote(id, false);
        done.recv_timeout(T).expect("witness: the kill decision ran");
        assert!(host.listings.load(Ordering::SeqCst) >= 1, "witness: the host was listed");
        if extra.is_some() {
            assert!(host.kills.lock().is_empty(), "{extra:?}: no kill on an incomplete listing: {:?}", host.kills.lock());
            assert_eq!(queued(s1), vec![(String::new(), 0)], "{extra:?}: kept queued, its instance unresolved");
        } else {
            assert_eq!(*host.ended.lock(), vec!["a1".to_string()], "control: ended");
        }
        unqueue(s1);
        PersistFile::delete(id);
    }
}

/// B4 (Astra 6): queue entries written before R16 record neither origin
/// nor instance. They are classified EXPLICITLY when the queue is read: a
/// local Pulse ssh record names its id — a Pulse kill (due); a typed
/// session's record — that tab's; none (its record deleted) — UNKNOWN,
/// held as a typed session's kill while the typed lane is off. R15 ran
/// every unclassified entry.
#[test]
fn a_legacy_queue_entry_is_classified_never_assumed() {
    let _q = TEST_QUEUE_LOCK.lock();
    crate::daemon::lockorder_tests::test_data_dir();
    let (unknown, pulse, typed_s, tab) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (pf, tf) = (Uuid::new_v4(), Uuid::new_v4());
    PersistFile { v: 1, hold_id: Some(pulse), session_live: true, ..Default::default() }.save(pf);
    PersistFile { v: 1, hold_id: Some(typed_s), session_live: true, typed_host: "k".into(), owner: Some(tab), ..Default::default() }.save(tf);
    let legacy = |sid: Uuid| -> PendingKill {
        serde_json::from_str(&format!(r#"{{"program":"ssh","args":["u@h"],"id":"{sid}","hashes":[],"at_ms":0,"tries":0}}"#)).expect("an R15 entry")
    };
    assert_eq!((legacy(unknown).v, legacy(unknown).typed), (0, None), "premise: a legacy entry");
    {
        let _g = PENDING_LOCK.lock();
        let mut v = pending_load();
        v.extend([legacy(unknown), legacy(pulse), legacy(typed_s)]);
        pending_save(&v);
    }
    let v = {
        let _g = PENDING_LOCK.lock();
        pending_load()
    };
    let get = |sid: Uuid| v.iter().find(|p| p.id == sid).cloned().expect("queued");
    assert_eq!(get(pulse).typed, None, "a Pulse ssh terminal's");
    assert_eq!(get(typed_s).typed, Some(tab), "a typed session's: its tab");
    assert_eq!(get(unknown).typed, Some(Uuid::nil()), "unknown origin: never assumed a Pulse kill");
    assert!([unknown, pulse, typed_s].iter().all(|s| get(*s).v == PENDING_V && get(*s).rev != 0), "migrated");
    test_typed_lane_env(Uuid::nil(), None);
    assert!(!pending_due(&get(unknown), 1), "unknown origin waits while the typed lane is off");
    assert!(pending_due(&get(pulse), 1), "a Pulse ssh terminal's kill is due");
    test_typed_lane_env(Uuid::nil(), Some("1"));
    for s in [unknown, pulse, typed_s] {
        unqueue(s);
    }
    PersistFile::delete(pf);
    PersistFile::delete(tf);
}

// ───────────────── B5: one capability grammar ─────────────────

/// A POSIX sh to run generated shell with (Git for Windows').
fn posix_sh() -> std::path::PathBuf {
    for p in [r"C:\Program Files\Git\bin\sh.exe", r"C:\Program Files\Git\usr\bin\sh.exe"] {
        if std::path::Path::new(p).is_file() {
            return p.into();
        }
    }
    panic!("no POSIX sh (Git for Windows) to run the generated shell with");
}

/// `C:\a\b` → `/c/a/b` (the sh's own spelling).
fn posix_path(p: &std::path::Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    match s.as_bytes() {
        [d, b':', ..] => format!("/{}{}", (*d as char).to_ascii_lowercase(), &s[2..]),
        _ => s,
    }
}

/// B5 (Astra 7b): the GENERATED kill body, run by a real POSIX sh against
/// a stand-in holder whose `version` prints each case, hands the qualified
/// kill over only when the holder's own grammar (`ctl::version_caps`: the
/// first line's whole words after `caps`) lists `kill-inst` — success,
/// absent, near-names, a word before `caps`, a second line, a glob (a file
/// named `kill-inst` lies in the shell's directory) and other whitespace.
/// Otherwise nothing reaches the holder: `noqual`, exit 9. The Rust mirror
/// of the grammar agrees on every case. (Only the trust helpers are
/// stubbed: the body's own text runs, quoted by `sh_c` exactly as the side
/// lane sends it.) R15 matched `*"kill-inst"*` anywhere in the output.
#[test]
fn the_kill_bodys_capability_gate_is_the_holders_grammar() {
    use std::os::windows::process::CommandExt;
    let id = Uuid::new_v4();
    let (h, inst) = ("0123456789ab", "a1");
    let home = std::env::temp_dir().join(format!("pulse-r16b-cap-{}", id.simple()));
    let dir = home.join(".pulse").join("rt").join(h);
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("pulse-hold"), "#!/bin/sh\nif [ \"$1\" = version ]; then cat \"${0%/*}/version.txt\"; exit 0; fi\necho \"KILLED $*\"\n").expect("holder");
    std::fs::write(home.join(KILL_INST_CAP), b"").expect("a file named like the capability");
    let body = kill_body_for(id, &[h.into()], inst).expect("a body");
    assert!(!body.contains('\'') && !body.contains('!') && !body.contains('\\'), "the body survives the side lane's quoting (sh_c)");
    let rest = body.strip_prefix(bootstrap::SH_TRUST).expect("the body starts with the trust helpers");
    let script = format!("__PH={}; __phok() {{ return 0; }}; {rest}", posix_path(&home));
    let cases: [(&str, bool); 11] = [
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps kill-inst\n", true),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps other kill-inst\n", true),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps\tkill-inst\r\n", true),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab\n", false),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps kill-inst2\n", false),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps xkill-inst\n", false),
        ("pulse-hold 0.1.22 proto 3 build kill-inst caps other\n", false),
        ("pulse-hold 0.1.22 proto 3 build xcapsx kill-inst caps other\n", false),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps other\nkill-inst\n", false),
        ("pulse-hold 0.1.22 proto 3 build 0123456789ab caps *\n", false),
        ("error: kill-inst is not available\n", false),
    ];
    for (out, want) in cases {
        assert_eq!(version_has_cap(out, KILL_INST_CAP), want, "the holder's grammar: {out:?}");
        std::fs::write(dir.join("version.txt"), out).expect("version");
        // Exactly as the side lane sends it: `sh -c '<body>'` (sh_c).
        let o = std::process::Command::new(posix_sh())
            .arg("-c")
            .arg(sh_c(&script))
            .current_dir(&home)
            .creation_flags(crate::NO_WINDOW)
            .output()
            .expect("sh ran");
        let stdout = String::from_utf8_lossy(&o.stdout);
        if want {
            assert!(stdout.contains(&format!("KILLED kill --id {id} --inst {inst}")) && o.status.code() == Some(0), "{out:?}: handed over: {stdout:?} {:?}", o.status);
        } else {
            assert!(!stdout.contains("KILLED"), "{out:?}: nothing reached the holder: {stdout:?}");
            assert!(stdout.lines().any(|l| l.trim() == KILL_NOQUAL) && o.status.code() == Some(9), "{out:?}: noqual: {stdout:?} {:?}", o.status);
        }
    }
    let _ = std::fs::remove_dir_all(&home);
}

// ───────────────── B6: the old sidecar after an identity change ─────────────────

/// B6 (Astra 8): the held session runs instance `old` of S1; its CLI
/// (claude, block K) is open, its M0 snapshot saved bound to that
/// incarnation, its sidecar reserved. The link dies and the reconnect
/// finds instance `new`: K's reservation ends, and the REAL sidecar
/// selection (the restore's `upgrade_before_launch`) never takes the old
/// incarnation's sidecar as its basis. Control: the same instance — it
/// does. R15 removed only the live CLI key: with no key held, the old
/// sidecar passed.
#[test]
fn an_old_instances_sidecar_is_no_basis_after_the_identity_changes() {
    for changed in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        let j = add_journal(&core, id);
        let _ = j.lock().append(&[b'x'; 40]);
        test_install_held(&core, id, 4);
        test_set_launch_off(&core, id, 10);
        let s1 = Uuid::new_v4();
        let cwd = "/home/u";
        let k = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            s.restore_tokens_all("AOUT".into(), Vec::new(), true);
            s.open_block_from(blocks::shell_id("AOUT"), "claude".into(), 3, 1);
            s.recs.last().map(|r| (r.epoch, r.start_off)).expect("open")
        };
        core.cli_blocks.lock().insert(id, k);
        let rec = PersistFile { outer_token: "AOUT".into(), cli_block: Some(k), ..live_file(s1, "old") };
        rec.save(id);
        test_edit_file(&core, id, |f| *f = rec.clone());
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.inst = "old".into();
        }
        assert!(remote_probe::reserve_sidecar_owner(id, k), "premise: K reserved the sidecar");
        let holder = core.persist_holder_incarnation(id);
        assert_eq!(holder, format!("{s1}:old"), "premise: the incarnation K runs in");
        remote_probe::save_sidecar(id, &remote_probe::ProbeSidecar { adapter: "claude".into(), cwd: cwd.into(), block_key: k, taken_ms: 0, listings: Vec::new(), overflow: false, holder })
            .expect("premise: K's M0 snapshot");
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.expect_reattach = true;
            rt.staged = None;
        }
        holder_at(&core, id, 4, 40, "hattach", &attach_json(false, if changed { "new" } else { "old" }, false));
        assert_eq!(test_attached(&core, id), Some(false), "premise: the reattach settled");
        assert_eq!(remote_probe::sidecar_owned_by(id, k), !changed, "the old incarnation's reservation ends with it");
        remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new(cwd));
        let mut meta = meta_of(&core, id);
        meta.inner_cli = Some(crate::state::InnerCli {
            adapter: "claude".into(),
            resume_token: Some("tok".into()),
            confidence: crate::state::CliConfidence::Explicit,
            cwd: cwd.into(),
            nested: false,
            token_self_reported: false,
        });
        let _ = remote_probe::upgrade_before_launch(&core, id, &mut meta);
        let judged: Vec<u64> = testpoint::gtrace_for(id).into_iter().filter(|(n, _)| *n == "probe-sidecar").map(|(_, v)| v).collect();
        assert_eq!(judged, vec![u64::from(!changed)], "changed={changed}: the old incarnation's sidecar is no basis");
        remote_probe::delete_sidecar(id);
        PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

// ───────────────── B7: cold journal and the session generation ─────────────────

fn sidecar_bytes(id: Uuid) -> Option<Vec<u8>> {
    std::fs::read(crate::state::journals_dir().join(format!("{id}.blocks.json"))).ok()
}

/// B7 (Astra 9): the terminal's journal is COLD (on disk, not open in this
/// daemon) and its blocks sidecar is one compaction ahead of it (a record
/// past the journal's head: a cold open repairs and SAVES it). A reattach
/// whose runtime is not bound to the session's spawn ("gen": another spawn
/// runs; "unbound": never bound) must recover nothing: the sidecar is
/// byte-identical, the journal is never opened. Control: bound — the cold
/// open recovers it. R15 cold-opened the journal (in the attach and in the
/// splice) before judging the binding.
#[test]
fn a_reattach_never_cold_recovers_history_it_is_not_admitted_to() {
    for leg in ["gen", "unbound", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        {
            let mut j = super::super::journal::Journal::open(id, 0).expect("journal");
            let _ = j.append(b"A's session output\r\n");
        }
        {
            let mut st = blocks::BlockStore::empty();
            st.open_block_from(blocks::shell_id("T"), "make".into(), 5000, 1);
            st.snapshot().save(id);
        }
        let before = sidecar_bytes(id);
        assert!(before.is_some() && !core.journals.lock().contains_key(&id), "premise: a cold journal, a sidecar ahead of it");
        test_install_held(&core, id, 3);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.file.inst = "i1".into();
            if leg == "unbound" {
                rt.gen = 0;
            }
        }
        if leg == "gen" {
            add_session(&core, id, 5);
        }
        holder_at(&core, id, 3, 20, "hattach", &attach_json(false, "i1", false));
        assert_eq!(test_attached(&core, id), Some(false), "({leg}) premise: the reattach was processed");
        assert!(testpoint::trace_for(id).contains(&"splice-session-read"), "({leg}) witness: the splice reached its admission");
        if leg == "control" {
            assert!(testpoint::trace_for(id).contains(&"journal-cold-recover"), "control: the cold open recovered");
            assert_ne!(sidecar_bytes(id), before, "control: the repaired sidecar was saved");
        } else {
            assert!(!testpoint::trace_for(id).contains(&"journal-cold-recover"), "({leg}) no cold recovery");
            assert_eq!(sidecar_bytes(id), before, "({leg}) the blocks sidecar is untouched");
            assert!(!core.journals.lock().contains_key(&id), "({leg}) the journal was never opened");
        }
        core.journals.lock().remove(&id);
        super::super::journal::Journal::delete(id);
        blocks::BlockStore::delete_sidecar(id);
        PersistFile::delete(id);
    }
}

/// B7 (Astra 9): a splice ("splice": a markless reattach) or a daemon-
/// authored append ("append") has READ its session (spawn 3) and is paused
/// there; spawn 3 then exits through its real finalizer, which removes the
/// session from the map and is paused before its drain (the runtime still
/// installed, still bound to 3). The operation must change nothing.
/// WITNESS: the exit removed the session first (`exit-before-drain`).
/// Control: no exit — it happens. R15 compared the runtime's generation
/// with the stale session snapshot.
#[test]
fn a_splice_or_append_whose_session_was_removed_after_its_snapshot_changes_nothing() {
    for (op, exits) in [("splice", true), ("splice", false), ("append", true), ("append", false)] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let drain = super::super::session::exit_drain(id).expect("session");
        super::super::session::drain_settle(&drain, true);
        let j = add_journal(&core, id);
        let _ = j.lock().append(b"A's session output, then the dead link's tail\r\n");
        test_install_held(&core, id, 3);
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.file.inst = "i1".into();
        }
        let before = {
            let j = j.lock();
            (j.tail_upto(j.absolute_len()), j.revision())
        };
        let point = if op == "splice" { "splice-session-read" } else { "append-session-read" };
        let (at, go) = testpoint::pause_for(point, id);
        let c2 = core.clone();
        let abs = j.lock().absolute_len();
        let epoch = test_epoch(&core, id);
        let work = std::thread::spawn(move || {
            if op == "splice" {
                holder_at(&c2, id, 3, abs, "hattach", &attach_json(false, "i1", false));
            } else {
                c2.typed_keep_screen(id, epoch);
            }
        });
        at.recv_timeout(T).expect("premise: the operation read its session");
        let mut exit = None;
        if exits {
            let (removed, resume) = testpoint::pause_for("exit-before-drain", id);
            let c3 = core.clone();
            exit = Some((std::thread::spawn(move || c3.on_exit(id, 3, Some(255))), resume));
            removed.recv_timeout(T).expect("witness: the exit removed the session");
            assert!(core.persist.lock().get(&id).is_some_and(|r| r.gen == 3), "premise: the runtime is still bound to spawn 3");
        }
        go.send(()).expect("go");
        join_within(work, 10, "the operation");
        let after = {
            let j = j.lock();
            (j.tail_upto(j.absolute_len()), j.revision())
        };
        if let Some((h, resume)) = exit {
            resume.send(()).expect("resume the exit");
            join_within(h, 30, "the exit");
            assert_eq!(after, before, "({op}) nothing changed in the removed session's history");
        } else {
            assert_ne!(after, before, "({op}) control: it happened");
        }
        PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

// ───────────────── Update safety ─────────────────

/// UPDATE SAFETY (the user's requirement): a Pulse update quiesces the
/// daemon — `C2D::Shutdown`'s persistence step (`flush_all`) — and the
/// NEW daemon (a fresh Core, a NEW embedded holder build: the host still
/// records the old one) plans the terminal again. Nothing of the update
/// ends the session: the record stays live under the same id and
/// instance, no launch authorization is revoked, no kill is sent or
/// queued, the checkpoint is kept, and the new daemon plans a REATTACH
/// through the build the session runs.
#[test]
fn an_update_never_ends_a_held_session() {
    let _q = TEST_QUEUE_LOCK.lock();
    let id = Uuid::new_v4();
    let s1 = Uuid::new_v4();
    let old_build = "0123456789ab".to_string();
    let (dest, args, host) = {
        let core = test_core();
        let (dest, args) = ssh_tab(&core, id);
        let host = host_for(&dest, Some((s1, "a1")));
        PersistFile { holder_build: old_build.clone(), ..live_file(s1, "a1") }.save(id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        let mut p = core.persist_plan(id, &meta_of(&core, id)).expect("held");
        p.staged.rotation = Some((p.rc_token.clone(), 0));
        let auth = p.auth.expect("an authorized launch");
        core.persist_install(id, 4, p, 0);
        holder_at(&core, id, 4, 0, "hattach", &attach_json(false, "a1", true));
        assert_eq!(test_attached(&core, id), Some(false), "premise: attached");
        // The quiesce: the Shutdown handler's persistence step.
        core.flush_all();
        assert!(auth.valid(), "the quiesce revoked no launch authorization");
        (dest, args, host)
    };
    // The update: the host records the OLD build; the new daemon embeds
    // another (its current build is not the host's).
    host_put(&host_key("ssh", &args), |e| e.sha = "f".repeat(64));
    let core = test_core();
    add_ssh_terminal(&core, id);
    core.state.lock().terminal_mut(id).expect("meta").args = args.clone();
    let disk = PersistFile::load(id);
    assert!(disk.session_live && disk.hold_id == Some(s1) && disk.inst == "a1", "the record is still the live session: {disk:?}");
    let p = core.persist_plan(id, &meta_of(&core, id)).expect("held after the update");
    assert!(p.expect_reattach && p.spawn.id == s1, "the new daemon reattaches the same session");
    assert!(p.spawn.hashes.contains(&old_build), "through the build it runs: {:?}", p.spawn.hashes);
    assert!(p.auth.is_some_and(|a| a.valid()), "its authorization stands");
    assert!(host.kills.lock().is_empty(), "no kill was sent: {:?}", host.kills.lock());
    assert!(queued(s1).is_empty(), "no kill was queued");
    assert_eq!(host.running.lock().clone(), Some((s1, "a1".to_string())), "the session runs");
    let _ = dest;
    PersistFile::delete(id);
}
