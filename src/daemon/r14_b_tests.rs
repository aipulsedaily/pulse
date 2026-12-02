//! Round 14, section B: a Pulse ssh fallback's shell identity (B1), the
//! instance-qualified Remote End (B2), versioned checkpoint commits (B3),
//! the attach's identity restoration (B4), CLI ownership of the resume
//! sidecar and the restored CLI key (B5), and the runtime ownership rule
//! with its lock order (B6). Production paths; interleavings forced with
//! testpoint barriers (never a sleep); every contention assertion has a
//! WITNESS that the competing worker reached the disputed acquisition (the
//! point hit right before it, and the lock observed held); each test fails
//! when the fix it pins is reverted (mutations: `scratchpad/r14-b.md`).
//!
//! A child of `persist` (registered there), like `r13_b_tests`.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, join_within, require_embedded_holders, test_core};
use crate::daemon::{blocks, privfile, remote_probe, testpoint, Core};

const T: Duration = Duration::from_secs(10);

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

fn rt_epoch(core: &Core, id: Uuid) -> Option<u64> {
    core.persist.lock().get(&id).map(|r| r.epoch)
}

fn scope(core: &Core, id: Uuid, token: &str) -> Option<blocks::HookScope> {
    core.blocks.lock().get(&id).and_then(|s| s.scope_of(token))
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

// ───────────────── B1: a fallback shell's identity ─────────────────

/// B1 (Astra 3a): a NEW incarnation's launch (its creation token recorded
/// before the spawn) hits a genuine S15 start failure: the attach client
/// runs the rc itself and that plain shell's first hook carries the
/// creation token (no `hattach` came). The relaunch from DISK must never
/// hand that token to another shell — it gets its own incarnation and its
/// own token (the old id stays a listable orphan). "save-failed": the
/// retirement's own save failed; the relaunch still honours it (owed in
/// memory). Control: a link that died before any shell spoke reuses the
/// unsettled incarnation and its token (its holder may exist). R13 kept
/// `pending` and `pending_token`: the relaunch ran the SAME token.
#[test]
fn a_fallback_shells_creation_token_is_never_handed_to_the_next_launch() {
    for leg in ["saved", "save-failed", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        // A host of its own: the fallback forgets the host's verification.
        let (_, args) = ssh_tab(&core, id);
        add_journal(&core, id);
        add_session(&core, id, 1);
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let mut p1 = core.persist_plan(id, &meta).expect("held");
        let (hold1, tok1) = (p1.spawn.id, p1.rc_token.clone());
        assert!(!p1.expect_reattach && PersistFile::load(id).pending_token == tok1, "({leg}) premise: a new incarnation, its token recorded");
        p1.staged.rotation = Some((tok1.clone(), 0));
        core.persist_install(id, 1, p1, 0);
        if leg != "control" {
            let path = test_checkpoint_path(id);
            if leg == "save-failed" {
                privfile::test_fail_writes(&path, true);
            }
            core.persist_before_hook(id, &tok1);
            privfile::test_fail_writes(&path, false);
            assert!(core.persist.lock().get(&id).is_some_and(|r| r.staged.is_none() && r.attached.is_none()), "({leg}) premise: the fallback settled");
            if leg == "save-failed" {
                assert_eq!(PersistFile::load(id).pending_token, tok1, "({leg}) premise: the retirement did not reach the disk");
            }
        }
        core.persist_retire(id);
        // The holder is re-checked on the host (verified again: no delivery
        // — nothing reaches a network).
        assert!(test_host_ok("ssh", &args), "premise: the host is verified again");
        let p2 = core.persist_plan(id, &meta).expect("held");
        if leg == "control" {
            assert_eq!((p2.spawn.id, p2.attach_tokens.clone()), (hold1, vec![tok1.clone()]), "control: the unsettled incarnation is reused, its token an attach candidate");
            assert_ne!(p2.rc_token, tok1, "control: R15 (B2) — the next launch runs its own token");
        } else {
            assert_ne!(p2.rc_token, tok1, "({leg}) the fallback shell's token is never another shell's");
            assert_ne!(p2.spawn.id, hold1, "({leg}) a creation of its own: a new incarnation");
            let disk = PersistFile::load(id);
            assert!(disk.retired_tokens.contains(&tok1) && disk.pending_token != tok1, "({leg}) retired on disk: {disk:?}");
        }
        PersistFile::delete(id);
    }
}

// ───────────────── B2: an instance-qualified Remote End ─────────────────

/// The host side of the holder's kill contract (r14-a): one session under
/// `running` (id, instance); a kill names the instance it is for.
#[derive(Default)]
struct FakeHost {
    running: Mutex<Option<(Uuid, String)>>,
    ended: Mutex<Vec<String>>,
    /// A pre-R14 build: it ignores `--inst` and prints only `killed`.
    old_build: bool,
}

fn fake_holder(h: Arc<FakeHost>) -> impl FnMut(&str) -> (i32, String) + Send + 'static {
    move |body: &str| {
        if body.contains(LS_MARK) {
            let mut out = format!("{LS_MARK}\n");
            if let Some((sid, inst)) = h.running.lock().clone() {
                out.push_str(&format!("{{\"id\":\"{sid}\",\"inst\":\"{inst}\",\"attached\":false,\"fg_shell\":true}}\n"));
            }
            return (0, out);
        }
        let rest = body.split("kill --id ").nth(1).and_then(|r| r.split(';').next()).unwrap_or("");
        let mut words = rest.split_whitespace();
        let id = words.next().and_then(|w| Uuid::parse_str(w).ok()).expect("a kill names its session");
        let expect = match (words.next(), words.next()) {
            (Some("--inst"), Some(i)) if !h.old_build => Some(i.to_string()),
            _ => None,
        };
        let mut running = h.running.lock();
        let Some((sid, inst)) = running.clone().filter(|(s, _)| *s == id) else { return (0, format!("absent {id}\n")) };
        if expect.as_ref().is_some_and(|e| *e != inst) {
            return (5, format!("replaced {sid} {inst}\n"));
        }
        h.ended.lock().push(inst.clone());
        *running = None;
        if h.old_build {
            (0, format!("killed {sid}\n"))
        } else {
            (0, format!("ended {sid} {inst}\nkilled {sid}\n"))
        }
    }
}

/// B2 (Astra 5): Remote End of session S1, decided for holder instance
/// `a1` — the instance its local record runs ("record"), or the one the
/// host's list showed for an orphan no record names ("orphan"). Paused
/// after the decision, before the kill reaches the host, the session is
/// REPLACED under the same id (instance `b2`; on "record" also locally — a
/// successor runtime of b2). The receiving holder must not end it, and
/// nothing local is completed. "control": no replacement — a1 ends, and so
/// does its local runtime. "old-build": the holder ignores `--inst` and
/// prints only `killed` — which instance ended is unverified: no local
/// completion. R13 sent an unqualified kill: b2 was ended.
#[test]
fn a_remote_end_never_ends_a_replacement_that_took_the_id_before_receipt() {
    for leg in ["record", "orphan", "control", "old-build"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = Arc::new(FakeHost { running: Mutex::new(Some((s1, "a1".into()))), old_build: leg == "old-build", ..Default::default() });
        test_side_lane(&dest, fake_holder(host.clone()));
        if leg == "orphan" {
            let l = core.persist_remote_sessions(id).expect("premise: the host's list");
            assert!(l.list.iter().any(|s| s.session == s1.to_string() && s.orphan), "({leg}) premise: S1 is listed as an orphan");
        } else {
            add_session(&core, id, 4);
            add_journal(&core, id);
            live_file(s1, "a1").save(id);
            test_install_held(&core, id, 4);
            test_edit_file(&core, id, |f| *f = live_file(s1, "a1"));
            if let Some(rt) = core.persist.lock().get_mut(&id) {
                rt.inst = "a1".into();
            }
        }
        let (at, go) = testpoint::pause_for("remote-end-sent", s1);
        let c2 = core.clone();
        let job = std::thread::spawn(move || c2.persist_remote_end(id, &s1.to_string(), None).map_err(|(c, m)| format!("{c}: {m}")));
        at.recv_timeout(T).expect("premise: the end was decided and is on its way");
        let replaced = matches!(leg, "record" | "orphan");
        let mut successor = None;
        if replaced {
            *host.running.lock() = Some((s1, "b2".into()));
            if leg == "record" {
                test_install_held(&core, id, 4);
                test_edit_file(&core, id, |f| *f = live_file(s1, "b2"));
                if let Some(rt) = core.persist.lock().get_mut(&id) {
                    rt.inst = "b2".into();
                }
                successor = rt_epoch(&core, id);
            }
        }
        go.send(()).expect("go");
        let res = join_within(job, 10, "the remote end");
        match leg {
            "record" | "orphan" => {
                assert!(res.is_err(), "({leg}) nothing was ended: an error, never a success");
                assert!(host.ended.lock().is_empty(), "({leg}) the replacement was not ended: {:?}", host.ended.lock());
                assert_eq!(host.running.lock().clone(), Some((s1, "b2".to_string())), "({leg}) the replacement runs");
                if leg == "record" {
                    let r = core.persist.lock().get(&id).map(|r| (r.epoch, r.hexit, r.file.session_live));
                    assert_eq!(r, successor.map(|e| (e, None, true)), "the successor runtime is left exactly as it is");
                }
            }
            "control" => {
                assert!(res.is_ok(), "control: ended: {res:?}");
                assert_eq!(*host.ended.lock(), vec!["a1".to_string()], "control: exactly a1 ended");
                assert_eq!(core.persist.lock().get(&id).and_then(|r| r.hexit), Some(0), "control: its local runtime is ended");
            }
            _ => {
                assert!(res.is_err(), "an unverified end is not a success: {res:?}");
                assert_eq!(core.persist.lock().get(&id).map(|r| (r.hexit, r.file.session_live)), Some((None, true)), "no local completion on an unverified end");
            }
        }
        PersistFile::delete(id);
    }
}

/// B2, pure: the verdict of a qualified kill needs the holder's own word
/// that it ended EXACTLY the expected instance.
#[test]
fn a_qualified_kill_succeeds_only_on_the_expected_instance_ended() {
    let id = Uuid::new_v4();
    assert_eq!(kill_verdict_for(Some(0), &format!("ended {id} a1\nkilled {id}\n"), id, Some("a1")).ok(), Some(KillAck::Ended(Some("a1".into()))));
    assert!(matches!(kill_verdict_for(Some(5), &format!("replaced {id} b2\n"), id, Some("a1")), Err(KillErr::Replaced(i)) if i == "b2"));
    assert!(kill_verdict_for(Some(0), &format!("killed {id}\n"), id, Some("a1")).is_err(), "a bare killed is unverified");
    assert!(kill_verdict_for(Some(0), &format!("ended {id} b2\nkilled {id}\n"), id, Some("a1")).is_err(), "another instance ended");
    assert_eq!(kill_verdict_for(Some(0), &format!("absent {id}\n"), id, Some("a1")).ok(), Some(KillAck::Absent));
    assert!(kill_verdict(Some(0), &format!("ended {id} ab12\nkilled {id}\n"), id).is_ok(), "unqualified: today's answer and the new one");
    assert!(kill_body_for(id, &["abcdef012345".into()], "a1").is_some_and(|b| b.contains(&format!("kill --id {id} --inst a1"))));
    assert!(kill_body_for(id, &["abcdef012345".into()], "a1; rm -rf /").is_none(), "never a non-holder instance on a command line");
}

// ───────────────── B3: versioned checkpoint commits ─────────────────

/// B3 (Astra 6): a launch plan for LIVE session S1 (instance a1) read the
/// record and decided to reattach it; paused before its commit, a Remote
/// End of that SAME session (same id, same instance) commits on disk.
/// The plan must decide again on the record as it is now: a new
/// incarnation, and the disk never names S1 live again. R13's
/// `save_checked` wrote the plan's old state with the newest sequence — the
/// ended session live again, and the launch re-created its id.
#[test]
fn a_launch_plan_never_names_live_a_session_ended_after_it_read_the_record() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let s1 = Uuid::new_v4();
    live_file(s1, "a1").save(id);
    let ended = core.remote_end_identities(s1);
    assert_eq!(ended.len(), 1, "premise: the record names S1");
    let (at, go) = testpoint::pause_for("plan-decided", id);
    let c2 = core.clone();
    let plan = std::thread::spawn(move || c2.persist_plan(id, &meta).map(|p| (p.spawn.id, p.expect_reattach)));
    at.recv_timeout(T).expect("premise: the plan decided on the record it read");
    core.persist_remote_ended(s1, &ended);
    assert!(!PersistFile::load(id).session_live, "premise: the end committed");
    go.send(()).expect("go");
    let (sid, reattach) = join_within(plan, 10, "the plan").expect("held");
    assert!(sid != s1 && !reattach, "the launch never reattaches (and re-creates) the ended session");
    let disk = PersistFile::load(id);
    assert!(!(disk.hold_id == Some(s1) && disk.session_live), "the ended session is never named live again: {disk:?}");
    assert_eq!(testpoint::trace_for(id).iter().filter(|p| **p == "plan-decided").count(), 2, "it decided again on the changed record");
    PersistFile::delete(id);
}

/// B3 (Astra 6), the other order: the Remote End of S1 decided (its
/// sequence minted) first; paused there, a launch plan rewrites S1's record
/// (an older record: the plan stamps its version — a real write, with a
/// newer sequence). The end must still end S1 on disk: it is judged on the
/// record's identity, not skipped behind the newer sequence. R13 skipped
/// it: the killed session stayed named live.
#[test]
fn a_remote_end_still_ends_its_session_after_a_plan_rewrote_its_record() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    require_embedded_holders(&meta.args);
    let s1 = Uuid::new_v4();
    PersistFile { v: 0, ..live_file(s1, "a1") }.save(id);
    let ended = core.remote_end_identities(s1);
    let (at, go) = testpoint::pause_for("remote-end-decided", id);
    let c2 = core.clone();
    let end = std::thread::spawn(move || c2.persist_remote_ended(s1, &ended));
    at.recv_timeout(T).expect("premise: the end minted its sequence");
    let p = core.persist_plan(id, &meta).expect("held");
    assert!(p.expect_reattach && p.spawn.id == s1 && PersistFile::load(id).v == 1, "premise: the plan rewrote S1's record");
    go.send(()).expect("go");
    join_within(end, 10, "the end");
    let disk = PersistFile::load(id);
    assert!(!disk.session_live && disk.hold_id == Some(s1), "the ended session is recorded ended: {disk:?}");
    PersistFile::delete(id);
}

/// B3 (Astra 6), the Kill path: Kill loaded the terminal's record (S1)
/// and is paused before recording the end; a successor launch records its
/// NEW incarnation S2. The Kill's end must apply to S1 only — S2's record
/// survives. Control: no successor — S1 is recorded ended. R13 saved the
/// loaded copy whole: S2's id and secret were lost.
#[test]
fn a_kill_never_writes_its_loaded_record_over_a_successors() {
    for successor in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = Arc::new(FakeHost { running: Mutex::new(Some((s1, "a1".into()))), ..Default::default() });
        test_side_lane(&dest, fake_holder(host.clone()));
        live_file(s1, "a1").save(id);
        let (at, go) = testpoint::pause_for("end-remote-loaded", id);
        let c2 = core.clone();
        let kill = std::thread::spawn(move || c2.persist_end_remote(id, false));
        at.recv_timeout(T).expect("premise: Kill loaded S1's record");
        let s2 = Uuid::new_v4();
        if successor {
            PersistFile { v: 1, hold_id: Some(s2), pending: true, pending_token: "T2".into(), secret: "cd".repeat(32), ..Default::default() }
                .save_checked(id)
                .expect("premise: the successor's incarnation is recorded");
        }
        go.send(()).expect("go");
        join_within(kill, 10, "the Kill");
        let disk = PersistFile::load(id);
        if successor {
            assert_eq!((disk.hold_id, disk.pending, disk.secret.as_str()), (Some(s2), true, "cd".repeat(32).as_str()), "the successor's record survives: {disk:?}");
        } else {
            assert!(disk.hold_id == Some(s1) && !disk.session_live, "control: S1 is recorded ended: {disk:?}");
        }
        PersistFile::delete(id);
    }
}

// ───────────────── B4: the attach's identity restoration ─────────────────

/// B4 (Astra 7): the record of instance "old" names the outer `AOUT`, a
/// nested `N1`, both verified; this daemon's live store has both live and
/// verified. A reattach finds instance "new": the settle clears what the
/// old instance owned and saves. Paused right there (`attach-settled`) —
/// before the restore replaced the live maps — a planned shutdown syncs
/// every held session ("shutdown"), or the ssh exits and its shells are
/// captured ("exit-capture"). Neither may certify the old instance's live
/// shells as the new one's: on disk nothing deeper is registered and
/// nothing is verified. Then a new daemon reloads it and reattaches the
/// (same, now) instance: `N1` is no scope. R13 synced the old store into
/// the new record.
#[test]
fn a_sync_before_the_restore_never_certifies_the_old_instances_shells() {
    for leg in ["shutdown", "exit-capture"] {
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
        let rec = PersistFile {
            outer_token: "AOUT".into(),
            nested_tokens: vec!["N1".into()],
            verified_tokens: vec!["AOUT".into(), "N1".into()],
            hooks_verified: true,
            verified_v: VERIFIED_V,
            ..live_file(Uuid::new_v4(), "old")
        };
        rec.save(id);
        test_edit_file(&core, id, |f| *f = rec.clone());
        core.blocks.lock().entry(id).or_insert_with(blocks::BlockStore::empty).restore_tokens_all("AOUT".into(), vec!["N1".into()], true);
        let (at, go) = testpoint::pause_for("attach-settled", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_at(&c2, id, 4, 0, "hattach", &attach_json(false, "new", false)));
        at.recv_timeout(T).expect("premise: the attach settled");
        assert_eq!(PersistFile::load(id).inst, "new", "({leg}) premise: the settle's save names the found instance");
        match leg {
            "shutdown" => core.flush_all(),
            _ => {
                let read_gen = core.persist_shells_gen(id);
                let (tokens, verified) = core.blocks.lock().get(&id).map(|s| (s.tokens(), s.verified_tokens())).expect("store");
                assert_eq!(tokens.1, vec!["N1".to_string()], "({leg}) premise: the live store still has the old instance's N1");
                core.persist_capture_held(id, tokens, verified, read_gen, false);
                let frozen = core.persist.lock().get(&id).and_then(|r| r.held_shells.as_ref().map(|h| (h.nested.clone(), h.verified.clone())));
                assert_eq!(frozen, Some((Vec::new(), Vec::new())), "({leg}) the capture freezes the record's identity, not the old live store's");
            }
        }
        let disk = PersistFile::load(id);
        assert!(
            disk.nested_tokens.is_empty() && disk.verified_tokens.is_empty() && !disk.hooks_verified,
            "({leg}) the old instance's shells are never certified as the new one's: {disk:?}"
        );
        go.send(()).expect("go");
        join_within(job, 10, "the reattach");
        drop(core);
        let core = test_core();
        seed(&core);
        test_edit_file(&core, id, |f| *f = PersistFile::load(id));
        holder_at(&core, id, 4, 0, "hattach", &attach_json(false, "new", false));
        assert!(matches!(scope(&core, id, "AOUT"), Some(blocks::HookScope::Outer)), "({leg}) control: the outer token is restored");
        assert!(scope(&core, id, "N1").is_none(), "({leg}) after a reload the old instance's nested shell is no scope");
        PersistFile::delete(id);
    }
}

// ───────────────── B5: CLI ownership ─────────────────

/// An R10-era block sidecar with two open records (`claude` at 2, `vim` at
/// 6): the `claude` key.
fn two_open_sidecar(id: Uuid) -> (u32, u64) {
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
    (recs[0].epoch, recs[0].start_off)
}

/// A marked reattach of instance i1 whose record names the CLI key `cli`.
fn marked_restore(core: &Core, id: Uuid, cli: (u32, u64)) {
    add_ssh_terminal(core, id);
    add_session(core, id, 6);
    let j = add_journal(core, id);
    let _ = j.lock().append(&[b'x'; 33]);
    test_install_held(core, id, 6);
    test_set_launch_off(core, id, 10);
    test_edit_file(core, id, |f| {
        f.inst = "i1".into();
        f.outer_token = "TOKOLD".into();
        f.cli_block = Some(cli);
    });
    test_expect_reattach(core, id);
    holder_at(core, id, 6, 40, "hattach", &attach_json(false, "i1", true));
    assert_eq!(test_attached(core, id), Some(false), "premise: the reattach was processed");
}

/// B5 (Astra 8): the first restore of an R10 two-open sidecar closes
/// `claude` (the record's CLI key) — and removes that key from the
/// checkpoint too, on disk. Then a crash, with the checkpoint still naming
/// the key (its save never landed), and a second full restore: it finds
/// the already-repaired single open record, closes nothing — and must
/// still not reinstate the ended command's key, and removes it from the
/// record. R13 compared with that restore's own closes only.
#[test]
fn an_ended_commands_cli_key_is_never_reinstated_across_two_restores() {
    let id = Uuid::new_v4();
    let claude = two_open_sidecar(id);
    let core = test_core();
    marked_restore(&core, id, claude);
    assert_eq!(core.cli_blocks.lock().get(&id), None, "premise: the first restore ended the key");
    assert_eq!(PersistFile::load(id).cli_block, None, "the removal is persisted in the checkpoint");
    let ends = |s: &blocks::BlockStore| s.recs.iter().filter(|r| r.end_off.is_none()).count();
    assert_eq!(ends(&blocks::BlockStore::load(id)), 1, "premise: the repair is on disk");
    drop(core);
    // The crash: the checkpoint still names the key (as if its save had
    // not landed); a new daemon restores again.
    let core = test_core();
    marked_restore(&core, id, claude);
    assert_eq!(core.cli_blocks.lock().get(&id), None, "the second restore never reinstates the ended command's key");
    assert_eq!(PersistFile::load(id).cli_block, None, "and removes it from the record");
    PersistFile::delete(id);
    blocks::BlockStore::delete_sidecar(id);
}

fn claude_cli(cwd: &str, token: Option<&str>) -> crate::state::InnerCli {
    crate::state::InnerCli {
        adapter: "claude".into(),
        resume_token: token.map(str::to_string),
        confidence: crate::state::CliConfidence::Explicit,
        cwd: cwd.into(),
        nested: false,
        token_self_reported: false,
    }
}

/// B5 (Astra 8), the production M0 leg: CLI block A's snapshot listing is
/// done (`m0-listed`) but not saved yet when A ENDS (its close: the
/// owner-checked follow-ons) — or when successor B is dispatched and saves
/// its own snapshot. A's late save must not land: no sidecar after A's
/// close; B's survives. Control: A's own listing is saved. R13 saved
/// whatever a listing carried.
#[test]
fn a_late_m0_listing_never_saves_after_its_cli_ended_or_a_successor_dispatched() {
    for leg in ["closed", "successor", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let cwd = "/home/u";
        remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new(cwd));
        let (a, b) = ((1u32, 21u64), (1u32, 77u64));
        let (at, go) = testpoint::pause_for("m0-listed", id);
        // (R15: the accept reserves; the dispatch only checks it.)
        assert!(remote_probe::reserve_sidecar_owner(id, a), "premise: A reserves at its accept");
        remote_probe::spawn_snapshot_leg(&core, id, &claude_cli(cwd, None), "ssh".into(), vec!["u@h".into()], a);
        at.recv_timeout(T).expect("premise: A's listing is done, its save pending");
        match leg {
            "closed" => {
                core.cli_blocks.lock().insert(id, a);
                assert!(core.cli_block_close_if(id, a), "premise: A's CLI block ended");
            }
            "successor" => {
                let saved = testpoint::arm_for("m0-saved", id);
                assert!(remote_probe::reserve_sidecar_owner(id, b), "premise: B reserves at its accept");
                remote_probe::spawn_snapshot_leg(&core, id, &claude_cli(cwd, None), "ssh".into(), vec!["u@h".into()], b);
                saved.recv_timeout(T).expect("premise: B's snapshot leg finished");
                assert_eq!(remote_probe::load_sidecar(id).map(|s| s.block_key), Some(b), "premise: B's sidecar");
            }
            _ => {}
        }
        let saved = testpoint::arm_for("m0-saved", id);
        go.send(()).expect("go");
        saved.recv_timeout(T).expect("A's snapshot leg finished");
        let on_disk = remote_probe::load_sidecar(id).map(|s| s.block_key);
        match leg {
            "closed" => assert_eq!(on_disk, None, "A's late listing never recreates the sidecar its close deleted"),
            "successor" => assert_eq!(on_disk, Some(b), "A's late listing never replaces B's sidecar"),
            _ => assert_eq!(on_disk, Some(a), "control: A's own listing is saved"),
        }
        remote_probe::delete_sidecar(id);
    }
}

/// B5 (Astra 8), the restore: the resume sidecar names CLI block A; the
/// store has a LATER `claude` launch (B — the CLI `inner_cli` now names),
/// or this daemon holds another block's CLI key. Neither may use A's
/// sidecar as the restore's basis. Control: A is the newest CLI launch and
/// no other key is held — valid.
#[test]
fn a_restore_uses_only_the_active_clis_sidecar() {
    for leg in ["later-cli", "other-key", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let cwd = "/home/u";
        let a = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            let sh = blocks::shell_id("T");
            s.open_block_from(sh, "claude".into(), 2, 1);
            let a = s.recs.last().map(|r| (r.epoch, r.start_off)).expect("A");
            if leg == "later-cli" {
                s.open_block_from(sh, "claude".into(), 9, 1);
            }
            a
        };
        if leg == "other-key" {
            core.cli_blocks.lock().insert(id, (a.0, a.1 + 500));
        }
        remote_probe::save_sidecar(id, &remote_probe::ProbeSidecar {
            adapter: "claude".into(),
            cwd: cwd.into(),
            block_key: a,
            taken_ms: 0,
            listings: Vec::new(),
            overflow: false,
            holder: String::new(),
        })
        .expect("premise: A's sidecar");
        remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new(cwd));
        let mut meta = core.state.lock().terminal(id).cloned().expect("meta");
        meta.inner_cli = Some(claude_cli(cwd, Some("tok")));
        let _ = remote_probe::upgrade_before_launch(&core, id, &mut meta);
        let judged: Vec<u64> = testpoint::gtrace_for(id).into_iter().filter(|(n, _)| *n == "probe-sidecar").map(|(_, v)| v).collect();
        let want = u64::from(leg == "control");
        assert_eq!(judged, vec![want], "({leg}) the sidecar is the restore's basis only when its block is the active CLI");
        remote_probe::delete_sidecar(id);
    }
}

/// B5 (Astra lock audit): the sidecar guard is PER TERMINAL. Terminal X's
/// M0 save is paused inside its guard (`sidecar-save-judging`, the guard
/// observed held); terminal Y's save still completes. R13's one
/// process-wide guard made every terminal's probe-file write wait for X's.
#[test]
fn one_terminals_sidecar_write_never_waits_for_anothers() {
    crate::daemon::lockorder_tests::test_data_dir();
    let (x, y) = (Uuid::new_v4(), Uuid::new_v4());
    let key = (1u32, 21u64);
    let side = |k| remote_probe::ProbeSidecar { adapter: "claude".into(), cwd: "/".into(), block_key: k, taken_ms: 0, listings: Vec::new(), overflow: false, holder: String::new() };
    assert!(remote_probe::reserve_sidecar_owner(x, key));
    let (at, go) = testpoint::pause_for("sidecar-save-judging", x);
    let sx = side(key);
    let jx = std::thread::spawn(move || remote_probe::save_sidecar_owned(x, &sx).is_ok_and(|w| w));
    at.recv_timeout(T).expect("premise: X's save is inside its guard");
    assert!(remote_probe::test_sidecar_guard_held(x), "premise: X's guard is held");
    let sy = side(key);
    let jy = std::thread::spawn(move || remote_probe::save_sidecar(y, &sy).is_ok());
    assert!(join_within(jy, 10, "Y's save while X's guard is held"), "Y's sidecar is written");
    go.send(()).expect("go");
    assert!(join_within(jx, 10, "X's save"), "X's sidecar is written");
    remote_probe::delete_sidecar(x);
    remote_probe::delete_sidecar(y);
}

// ───────────────── B6: runtime ownership and its lock order ─────────────────

/// The splice fixture: a held runtime on spawn 3 (instance i1), a markless
/// reattach of the same instance ahead.
fn splice_fixture(core: &Core, id: Uuid) -> (u64, u64) {
    add_ssh_terminal(core, id);
    add_session(core, id, 3);
    let j = add_journal(core, id);
    let _ = j.lock().append(b"A's session output, then the dead link's tail\r\n");
    test_install_held(core, id, 3);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
        rt.file.inst = "i1".into();
    }
    let abs = j.lock().absolute_len();
    (test_epoch(core, id), abs)
}

/// B6 (Neon 2 F3, Astra lock audit): the splice never takes `sessions`
/// under the terminal's runtime ownership. With `sessions` held by another
/// thread from the moment the splice is about to take the owner
/// (`splice-enter`), the splice still reaches its publication. R13 read the
/// session under the owner — `RT_OWNERS → sessions`, the documented order
/// reversed: it blocked here, holding the owner.
#[test]
fn a_splice_never_takes_sessions_under_the_runtime_owner() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (_, abs) = splice_fixture(&core, id);
    let (at, go) = testpoint::pause_for("splice-enter", id);
    let c2 = core.clone();
    let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json(false, "i1", false)));
    at.recv_timeout(T).expect("premise: the splice is about to take the owner");
    let published = testpoint::arm_for("splice-publish-judged", id);
    let reached = {
        let _sessions = core.sessions.lock();
        go.send(()).expect("go");
        published.recv_timeout(T).is_ok()
    };
    assert!(reached, "the splice reached its publication while another thread held `sessions`");
    join_within(job, 10, "the reattach");
    assert!(!test_rt_owner_held(id), "the owner is released");
    PersistFile::delete(id);
}

/// B6 (Astra 9): a splice paused AFTER its final judgement holds the
/// terminal's runtime ownership; the runtime's retirement — its spawn's
/// exit, a launch giving its spawn up, the terminal's deletion — is a
/// competing writer of the same map. WITNESS: the retirement reached the
/// ownership and FOUND IT HELD (`rt-owner-contended`: its failed `try_lock`, R15) and the owner is observed held;
/// it has not removed the runtime. Released, the splice publishes, then the
/// runtime goes. R13 retired with the global `persist` alone: in that
/// window the splice published into a terminal whose runtime was gone.
#[test]
fn a_runtime_is_never_retired_between_a_splices_judgement_and_publication() {
    for leg in ["exit", "uninstall", "delete"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (a, abs) = splice_fixture(&core, id);
        let (at, go) = testpoint::pause_for("splice-publish-judged", id);
        let c2 = core.clone();
        let job = std::thread::spawn(move || holder_at(&c2, id, 3, abs, "hattach", &attach_json(false, "i1", false)));
        at.recv_timeout(T).expect("premise: the publication is judged A's own");
        let reached = testpoint::arm_for("rt-owner-contended", id);
        let c3 = core.clone();
        let retire = std::thread::spawn(move || match leg {
            "exit" => {
                c3.persist_on_exit(id, 3);
            }
            "uninstall" => c3.persist_uninstall_launch(id, a),
            _ => c3.persist_retire(id),
        });
        reached.recv_timeout(T).expect("witness: the retirement reached the ownership acquisition");
        assert!(test_rt_owner_held(id), "({leg}) witness: the owner is held (by the paused splice)");
        assert_eq!(rt_epoch(&core, id), Some(a), "({leg}) the runtime is not retired while the publication is pending");
        go.send(()).expect("go");
        join_within(job, 10, "the splice");
        join_within(retire, 10, "the retirement");
        assert_eq!(rt_epoch(&core, id), None, "({leg}) retired after the publication");
        if leg == "delete" {
            assert!(!test_rt_owner_known(id), "a deleted terminal's ownership entry goes");
        }
        PersistFile::delete(id);
    }
}

/// B6 (Astra 9, "carry the session generation through splice
/// publication"): the session a splice publishes into is read BEFORE the
/// runtime ownership — so the publication checks that it is the spawn the
/// runtime is bound to. Here the runtime is bound to spawn 3 while spawn 5
/// is the terminal's session (a successor spawn the runtime never bound):
/// the splice must not replace spawn 5's preface. Control: the runtime's
/// own spawn's preface is replaced (the publication happens).
#[test]
fn a_splice_publishes_only_into_the_spawn_its_runtime_is_bound_to() {
    for successor in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (_, abs) = splice_fixture(&core, id);
        if successor {
            add_session(&core, id, 5);
        }
        if let Some(s) = core.sessions.lock().get(&id) {
            s.preface.lock().push_info_line("SESSION-OWN-PREFACE");
        }
        holder_at(&core, id, 3, abs, "hattach", &attach_json(false, "i1", false));
        assert_eq!(test_attached(&core, id), Some(false), "premise: the reattach was processed");
        let preface = core.sessions.lock().get(&id).map(|s| s.preface.lock().bytes.clone()).unwrap_or_default();
        let kept = String::from_utf8_lossy(&preface).contains("SESSION-OWN-PREFACE");
        assert_eq!(kept, successor, "successor {successor}: only the bound spawn's preface is replaced by the splice");
        PersistFile::delete(id);
    }
}

// ───────────────── the lock audit: no log file write under a writer ─────────────────

/// Astra lock audit: the user's typing takes the terminal's PTY writer and
/// stops an in-flight chain re-establish there (`cancel_reestablish`, which
/// also pushes the CLI resume hint into the preface). Neither line is
/// written to the log while the writer — or `sessions` — is held: they go
/// through the thread's deferral and are written after. R13 logged both
/// under the writer (and the hint under `sessions`).
#[test]
fn the_users_typing_never_writes_the_log_under_the_pty_writer() {
    use crate::daemon::nesthook::{LOG_PROBE, LOG_SEEN};
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 1);
    add_journal(&core, id);
    let e = crate::daemon::reestablish::reestablish_entry(id, vec!["sudo su".into()], Some(("claude --resume X".into(), "HINT-R14-B".into())), 1).expect("entry");
    core.reestablish.lock().insert(id, e);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
    let c = core.clone();
    LOG_PROBE.with(|p| {
        *p.borrow_mut() = Some(Box::new(move || {
            let mut held = Vec::new();
            if writer.try_lock().is_none() {
                held.push("writer");
            }
            if c.sessions.try_lock().is_none() {
                held.push("sessions");
            }
            held
        }))
    });
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    let _ = core.write_user_input(id, b"x", "the user typed");
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    assert!(!core.reestablish.lock().contains_key(&id), "premise: the chain stopped");
    for want in ["re-establish stopped", "resume skipped"] {
        let (_, held) = seen.iter().find(|(m, _)| m.contains(want)).unwrap_or_else(|| panic!("premise: logged {want:?}: {seen:?}"));
        assert!(held.is_empty(), "{want:?} was written with {held:?} held");
    }
    // A caller with no deferral scope (the session's exit stops the chain
    // too): the hint's line is written after `sessions` is released.
    let e = crate::daemon::reestablish::reestablish_entry(id, vec!["sudo su".into()], Some(("claude --resume X".into(), "HINT-R14-B".into())), 1).expect("entry");
    core.reestablish.lock().insert(id, e);
    let c = core.clone();
    LOG_PROBE.with(|p| *p.borrow_mut() = Some(Box::new(move || if c.sessions.try_lock().is_none() { vec!["sessions"] } else { Vec::new() })));
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    core.cancel_reestablish(id, "session exited");
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    let (_, held) = seen.iter().find(|(m, _)| m.contains("resume skipped")).unwrap_or_else(|| panic!("premise: logged: {seen:?}"));
    assert!(held.is_empty(), "the hint was written with {held:?} held");
}

/// Astra lock audit: a holder's credential read the daemon does not answer
/// (its runtime is bound to another spawn than the one in front) is logged
/// with the terminal's PTY writer released. R13 wrote the log under it.
#[test]
fn an_unanswered_auth_read_never_writes_the_log_under_the_pty_writer() {
    use crate::daemon::nesthook::{LOG_PROBE, LOG_SEEN};
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 5);
    add_journal(&core, id);
    test_install_held(&core, id, 4);
    let writer = core.sessions.lock().get(&id).map(|s| s.writer.clone()).expect("writer");
    LOG_PROBE.with(|p| *p.borrow_mut() = Some(Box::new(move || if writer.try_lock().is_none() { vec!["writer"] } else { Vec::new() })));
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    holder_at(&core, id, 4, 0, "hauth", r#"{"inert":1,"wait_ms":20000,"ack":1}"#);
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    let (_, held) = seen.iter().find(|(m, _)| m.contains("auth request is not answered")).unwrap_or_else(|| panic!("premise: logged: {seen:?}"));
    assert!(held.is_empty(), "written with {held:?} held");
    assert_eq!(core.persist.lock().get(&id).map(|r| r.auth), Some(AuthState::Open), "premise: nothing was decided");
}
