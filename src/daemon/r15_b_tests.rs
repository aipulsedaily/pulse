//! Round 15, section B: Remote End of the SELECTED instance and qualified
//! kills everywhere (B1), durable fallback-token retirement with a token
//! per launch (B2), the launch authorization that End/Delete revoke and the
//! versioned load that tells deletion and unreadability from absence (B3),
//! CLI ownership on restore and delete (B4), the splice's bound-spawn check
//! before its first durable mutation (B5), mark certification while the
//! identity restores (B6) and logging after every lock (B7). Production
//! paths; interleavings forced with testpoint barriers (never a sleep);
//! every negative assertion has a witness that the competing worker
//! reached the contested point; each test fails when the fix it pins is
//! reverted (mutations: `scratchpad/r15-b.md`).
//!
//! A child of `persist` (registered there), like `r14_b_tests`.

use super::*;
use crate::daemon::lockorder_tests::{add_journal, add_session, add_ssh_terminal, capture_writes, join_within, test_core};
use crate::daemon::{blocks, privfile, remote_probe, testpoint, ClientConn, Core};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc::{sync_channel, Receiver};

const T: Duration = Duration::from_secs(10);
const ACK: &str = r#"{"inert":1,"wait_ms":20000,"ack":1}"#;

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

// ───────────────── the host side: the holder's contract ─────────────────

/// The host side of the side lane (the holder's contract, r14-a/r15-a):
/// at most one session runs under `running` (id, instance). Its `version`
/// advertises `KILL_INST_CAP` unless `old_build`. The kill body is run as
/// the shell would: a qualified kill reaches the holder only through the
/// capability gate in the body; an old build behind the gate is never
/// handed it — handed an UNGATED kill, it ignores `--inst` (a pre-R14
/// build) and ends whatever runs.
#[derive(Default)]
struct FakeHost {
    running: Mutex<Option<(Uuid, String)>>,
    ended: Mutex<Vec<String>>,
    old_build: bool,
    /// Extra raw lines every listing carries (an `incomplete` record…).
    extra: Mutex<Vec<String>>,
    /// `unknown: true` for the running session's listing line.
    unknown: AtomicBool,
    listings: AtomicUsize,
    kills: Mutex<Vec<String>>,
}

fn fake_holder(h: Arc<FakeHost>) -> impl FnMut(&str) -> (i32, String) + Send + 'static {
    move |body: &str| {
        if body.contains(LS_MARK) {
            h.listings.fetch_add(1, Ordering::SeqCst);
            let mut out = format!("{LS_MARK}\n");
            if let Some((sid, inst)) = h.running.lock().clone() {
                if h.unknown.load(Ordering::SeqCst) {
                    out.push_str(&format!("{{\"id\":\"{sid}\",\"unknown\":true}}\n"));
                } else {
                    out.push_str(&format!("{{\"id\":\"{sid}\",\"inst\":\"{inst}\",\"attached\":false,\"fg_shell\":true}}\n"));
                }
            }
            for l in h.extra.lock().iter() {
                out.push_str(l);
                out.push('\n');
            }
            return (0, out);
        }
        // The shell's view of the kill body: the capability gate.
        let gated = body.contains(&format!("if {SH_CAP_FN} \"$__pv\" {KILL_INST_CAP}; then"));
        if gated && h.old_build {
            return (9, format!("{KILL_NOQUAL}\n"));
        }
        let rest = body.split("kill --id ").nth(1).and_then(|r| r.split(';').next()).unwrap_or("");
        h.kills.lock().push(rest.to_string());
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

/// A GUI client (full scope) and its queue.
fn gui(core: &Core) -> (Arc<ClientConn>, Receiver<Arc<[u8]>>) {
    let (tx, rx) = sync_channel::<Arc<[u8]>>(256);
    let c = Arc::new(ClientConn { tx, attached: Mutex::new(HashSet::new()), alive: AtomicBool::new(true), sock: None, token: None, scope: crate::protocol::SCOPE_FULL, self_session: None, proto: crate::protocol::PROTO });
    core.clients.lock().push(c.clone());
    (c, rx)
}

/// The next `RemoteSessions` reply for terminal `id` (bounded wait).
fn remote_reply(rx: &Receiver<Arc<[u8]>>, id: Uuid) -> (Vec<crate::protocol::CtlRemoteSession>, String) {
    let deadline = Instant::now() + T;
    loop {
        let f = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("a RemoteSessions reply");
        if let Ok(D2C::RemoteSessions { id: x, sessions, error, .. }) = crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])) {
            if x == id {
                return (sessions, error);
            }
        }
    }
}

/// The holder instance a listed row SHOWED (its own `ls` JSON).
fn row_inst(s: &crate::protocol::CtlRemoteSession) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&s.raw).ok()?["inst"].as_str().map(str::to_string)
}

// ───────────────── B1: Remote End of the selected instance ─────────────────

/// B1 (Astra 5, Neon 2 R14-2, Neon 1 F7), through the GUI protocol: two
/// clients. Client A lists the host (S1 runs instance a1); the session is
/// then RESTARTED under the same id (instance b2) and client B lists it.
/// A clicks End on the row IT saw: the daemon must end exactly a1 — so
/// nothing, b2 keeps running and A is told. Control: B's click on its own
/// row ends b2. R14 took the instance from the host's most recent listing
/// (B's): A's click ended b2.
#[test]
fn a_remote_end_ends_only_the_instance_of_the_row_the_user_clicked() {
    let core = test_core();
    let id = Uuid::new_v4();
    let (dest, _) = ssh_tab(&core, id);
    let s1 = Uuid::new_v4();
    let host = Arc::new(FakeHost { running: Mutex::new(Some((s1, "a1".into()))), ..Default::default() });
    test_side_lane(&dest, fake_holder(host.clone()));
    let (a, arx) = gui(&core);
    let (b, brx) = gui(&core);
    core.handle_message(&a, C2D::RemoteSessions { id });
    let (rows_a, _) = remote_reply(&arx, id);
    let row_a = rows_a.iter().find(|s| s.session == s1.to_string()).expect("premise: A sees S1");
    assert_eq!(row_inst(row_a).as_deref(), Some("a1"), "premise: A's row shows a1");
    // The restart between A's listing and A's click.
    *host.running.lock() = Some((s1, "b2".into()));
    core.handle_message(&b, C2D::RemoteSessions { id });
    let (rows_b, _) = remote_reply(&brx, id);
    let row_b = rows_b.iter().find(|s| s.session == s1.to_string()).expect("premise: B sees S1");
    assert_eq!(row_inst(row_b).as_deref(), Some("b2"), "premise: B's row shows b2");
    // A clicks End on its own (stale) row.
    core.handle_message(&a, C2D::RemoteEnd { id, session: s1.to_string(), inst: row_inst(row_a) });
    let (_, err) = remote_reply(&arx, id);
    assert!(!err.is_empty(), "A is told nothing was ended");
    assert!(host.ended.lock().is_empty(), "b2 was not ended by a click on a1's row: {:?}", host.ended.lock());
    assert_eq!(host.running.lock().clone(), Some((s1, "b2".to_string())), "b2 runs");
    assert!(host.kills.lock().iter().all(|k| k.contains("--inst a1")), "the kill was for a1 only: {:?}", host.kills.lock());
    // Control: B's click on its own row ends b2.
    core.handle_message(&b, C2D::RemoteEnd { id, session: s1.to_string(), inst: row_inst(row_b) });
    let (_, err) = remote_reply(&brx, id);
    assert!(err.is_empty(), "control: ended: {err}");
    assert_eq!(*host.ended.lock(), vec!["b2".to_string()], "control: exactly b2 ended");
}

/// B1 (Neon 2 R14-2, Astra 5): an End with NO instance (no row instance,
/// no record that learned one — an unsettled creation) is decided by a
/// fresh listing ONLY: complete and without the id → settled ended locally
/// with NO kill sent; incomplete, or the id listed without an instance →
/// nothing ended, nothing sent (fail closed); listed with an instance →
/// exactly that one. WITNESS: the listing ran. R14 sent an unqualified
/// `kill --id` whenever the fresh listing did not name the id.
#[test]
fn an_end_with_no_instance_never_sends_an_unqualified_kill() {
    for leg in ["complete-absent", "incomplete", "unknown", "listed"] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let running = matches!(leg, "unknown" | "listed").then(|| (s1, "c3".to_string()));
        let host = Arc::new(FakeHost { running: Mutex::new(running), ..Default::default() });
        host.unknown.store(leg == "unknown", Ordering::SeqCst);
        if leg == "incomplete" {
            host.extra.lock().push(r#"{"incomplete":"a session dir could not be read"}"#.into());
        }
        test_side_lane(&dest, fake_holder(host.clone()));
        // An unsettled creation of S1: its record never learned an instance.
        PersistFile { v: 1, hold_id: Some(s1), pending: true, pending_token: "P1".into(), secret: "ab".repeat(32), ..Default::default() }.save(id);
        let res = core.persist_remote_end(id, &s1.to_string(), None);
        assert!(host.listings.load(Ordering::SeqCst) >= 1, "({leg}) witness: the host was listed");
        let disk = PersistFile::load(id);
        match leg {
            "complete-absent" => {
                assert!(res.is_ok(), "({leg}) a proven absence is an end: {res:?}");
                assert!(host.kills.lock().is_empty(), "({leg}) no kill was sent: {:?}", host.kills.lock());
                assert!(!disk.pending && !disk.session_live, "({leg}) settled ended locally: {disk:?}");
            }
            "incomplete" | "unknown" => {
                assert!(res.is_err(), "({leg}) nothing is known to have ended: {res:?}");
                assert!(host.kills.lock().is_empty(), "({leg}) no kill was sent: {:?}", host.kills.lock());
                assert!(disk.pending, "({leg}) the record is left as it was: {disk:?}");
            }
            _ => {
                assert!(res.is_ok(), "({leg}) ended: {res:?}");
                assert_eq!(*host.kills.lock(), vec![format!("{s1} --inst c3")], "({leg}) qualified with the listed instance");
                assert_eq!(*host.ended.lock(), vec!["c3".to_string()]);
            }
        }
        PersistFile::delete(id);
    }
}

/// B1 (Astra 5, mixed builds): the host's holder is an OLDER build that
/// does not advertise the qualified kill (and would ignore `--inst`).
/// Remote End of the selected row, Kill of the terminal and a queued retry
/// must all leave the remote holder RUNNING (observed on the host) — and
/// say nothing was ended. Control: a current build ends it. R14 only
/// checked that `version` ran: the old build ended the session, and Pulse
/// merely refused to record it.
#[test]
fn an_old_holder_build_is_never_handed_a_kill_it_would_not_qualify() {
    for (leg, old) in [("end", true), ("kill", true), ("queued", true), ("control", false)] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, args) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = Arc::new(FakeHost { running: Mutex::new(Some((s1, "a1".into()))), old_build: old, ..Default::default() });
        test_side_lane(&dest, fake_holder(host.clone()));
        live_file(s1, "a1").save(id);
        let ok = match leg {
            "end" | "control" => core.persist_remote_end(id, &s1.to_string(), Some("a1")).is_ok(),
            "kill" => {
                let done = testpoint::arm_for("end-remote-done", s1);
                core.persist_end_remote(id, false);
                done.recv_timeout(T).expect("witness: the Kill's remote end ran");
                !pending_ids().contains(&s1)
            }
            _ => {
                let entry = host_get(&host_key("ssh", &args));
                let (hashes, _) = Core::usable_hashes(entry.as_ref(), &PersistFile::default());
                let mut p = PendingKill { program: "ssh".into(), args: args.clone(), id: s1, hashes, at_ms: 0, tries: 0, interactive: false, next_ms: 0, handed_ms: 0, inst: "a1".into(), typed: None, ..Default::default() };
                pending_kill_run(&mut p).is_ok()
            }
        };
        if old {
            assert!(!ok, "({leg}) nothing was ended: never a success");
            assert!(host.ended.lock().is_empty(), "({leg}) the old build ended nothing: {:?}", host.ended.lock());
            assert_eq!(host.running.lock().clone(), Some((s1, "a1".to_string())), "({leg}) the remote holder still runs");
        } else {
            assert!(ok, "control: ended");
            assert_eq!(*host.ended.lock(), vec!["a1".to_string()], "control: a current build ends exactly a1");
        }
        let _ = pending_ack(s1);
        PersistFile::delete(id);
    }
}

/// B1 (Astra 5): Kill of a terminal whose held session S1 runs instance a1
/// (its runtime's) — while a REPLACEMENT b2 took S1 on the host. The kill
/// carries a1: b2 is left alone, and the queued retry would carry it too.
/// Control: no replacement — a1 ends. R14's Kill/Delete and its queue
/// were unqualified: b2 was ended.
#[test]
fn kill_and_its_queued_retry_carry_the_instance_they_end() {
    for replaced in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        let (dest, _) = ssh_tab(&core, id);
        let s1 = Uuid::new_v4();
        let host = Arc::new(FakeHost { running: Mutex::new(Some((s1, if replaced { "b2" } else { "a1" }.into()))), ..Default::default() });
        test_side_lane(&dest, fake_holder(host.clone()));
        add_session(&core, id, 4);
        add_journal(&core, id);
        live_file(s1, "a1").save(id);
        test_install_held(&core, id, 4);
        test_edit_file(&core, id, |f| *f = live_file(s1, "a1"));
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.inst = "a1".into();
        }
        let done = testpoint::arm_for("end-remote-done", s1);
        core.persist_end_remote(id, false);
        done.recv_timeout(T).expect("witness: the Kill's remote end ran");
        assert!(host.kills.lock().iter().all(|k| k.contains("--inst a1")) && !host.kills.lock().is_empty(), "({replaced}) qualified with a1: {:?}", host.kills.lock());
        if replaced {
            assert!(host.ended.lock().is_empty(), "the replacement b2 survives: {:?}", host.ended.lock());
            assert_eq!(host.running.lock().clone(), Some((s1, "b2".to_string())));
            assert!(!pending_ids().contains(&s1), "a1 is gone: nothing of it is left to end (not queued)");
        } else {
            assert_eq!(*host.ended.lock(), vec!["a1".to_string()], "control: a1 ended");
        }
        let _ = pending_ack(s1);
        PersistFile::delete(id);
    }
}

/// B1 (Opus A nit): a TYPED session's queued kill is never run while the
/// experimental typed lane is off; with it on, it is due again.
#[test]
fn a_typed_sessions_queued_kill_waits_while_the_typed_lane_is_off() {
    let tab = Uuid::new_v4();
    let p = PendingKill {
        program: "ssh".into(),
        args: vec!["u@h".into()],
        id: Uuid::new_v4(),
        hashes: vec![],
        at_ms: 0,
        tries: 0,
        interactive: false,
        next_ms: 0,
        handed_ms: 0,
        inst: "a1".into(),
        typed: Some(tab),
        ..Default::default()
    };
    test_typed_lane_env(tab, None);
    assert!(!pending_due(&p, 1), "lane off: a typed session's kill is not run");
    test_typed_lane_env(tab, Some("1"));
    assert!(pending_due(&p, 1), "lane on: due");
    assert!(pending_due(&PendingKill { typed: None, ..p }, 1), "a Pulse ssh session's kill is due either way");
}

// ───────────────── B2: one token per launch, retired durably ─────────────────

/// B2 (Astra 6, Neon 1 F2): a NEW incarnation's launch hits a start
/// failure; its fallback shell runs the launch's rc and speaks with the
/// creation token. "saved": its retirement reaches the disk; "save-failed":
/// every write of it fails. Then the daemon is GONE (a crash): a FRESH
/// Core, with nothing this process owed in memory — only the checkpoint
/// on disk — plans the next launch. That plan never hands the fallback's
/// token to a shell (its rc runs a token of its own); at most it keeps it
/// as an attach candidate of an unsettled incarnation. R14 reused the
/// recorded token for the next creation: after a failed save its
/// in-memory retirement died with the process.
#[test]
fn a_fallback_shells_token_never_runs_again_after_a_crash() {
    for leg in ["saved", "save-failed"] {
        let id = Uuid::new_v4();
        let tok1 = {
            let core = test_core();
            ssh_tab(&core, id);
            add_journal(&core, id);
            add_session(&core, id, 1);
            let meta = core.state.lock().terminal(id).cloned().expect("meta");
            let mut p1 = core.persist_plan(id, &meta).expect("held");
            let tok1 = p1.rc_token.clone();
            assert_eq!(PersistFile::load(id).pending_token, tok1, "({leg}) premise: its creation token is recorded");
            p1.staged.rotation = Some((tok1.clone(), 0));
            core.persist_install(id, 1, p1, 0);
            let path = test_checkpoint_path(id);
            privfile::test_fail_writes(&path, leg == "save-failed");
            core.persist_before_hook(id, &tok1);
            privfile::test_fail_writes(&path, false);
            if leg == "save-failed" {
                assert_eq!(PersistFile::load(id).pending_token, tok1, "({leg}) premise: the retirement never reached the disk");
            }
            tok1
        };
        // The crash: what the process owed in memory is gone.
        test_retire_due_forget(id);
        let core = test_core();
        let (_, args) = ssh_tab(&core, id);
        assert!(test_host_ok("ssh", &args), "premise: verified again (no network)");
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let p2 = core.persist_plan(id, &meta).expect("held");
        assert_ne!(p2.rc_token, tok1, "({leg}) the fallback shell's token is never run by another shell");
        assert_eq!(PersistFile::load(id).pending_token, p2.rc_token, "({leg}) the next launch records its OWN creation token");
        if leg == "saved" {
            assert!(!p2.attach_tokens.contains(&tok1) && PersistFile::load(id).retired_tokens.contains(&tok1), "({leg}) retired on disk");
        }
        PersistFile::delete(id);
    }
}

/// B2 (Neon 1 F2): the fallback's retirement is OWED from the settlement's
/// own persist hold and written to the record AS IT IS ON DISK. Paused
/// right after that hold (`fallback-settled`, nothing written yet):
///  - "plan": a concurrent launch plans — it already honours the
///    retirement (a new incarnation; no attach candidate names the token).
///    R14 registered it only after its save FAILED: this plan reused it;
///  - "writer": a concurrent writer commits a newer write of the record
///    (the fallback's ordered save is then skipped behind it) — the
///    retirement still reaches the disk. R14's ordered save was skipped
///    silently and the retirement lost.
#[test]
fn a_fallback_retirement_is_owed_from_its_hold_and_written_to_the_record_on_disk() {
    for leg in ["plan", "writer"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        add_journal(&core, id);
        add_session(&core, id, 1);
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let mut p1 = core.persist_plan(id, &meta).expect("held");
        let (hold1, tok1) = (p1.spawn.id, p1.rc_token.clone());
        p1.staged.rotation = Some((tok1.clone(), 0));
        core.persist_install(id, 1, p1, 0);
        let (at, go) = testpoint::pause_for("fallback-settled", id);
        let c2 = core.clone();
        let t1 = tok1.clone();
        let hook = std::thread::spawn(move || c2.persist_before_hook(id, &t1));
        at.recv_timeout(T).expect("premise: the fallback settled in its hold, nothing written yet");
        assert_eq!(PersistFile::load(id).pending_token, tok1, "({leg}) premise: the disk still names the token");
        if leg == "plan" {
            // (The fallback forgot the host's verification: verified again —
            // no delivery, nothing reaches a network.)
            assert!(test_host_ok("ssh", &meta.args), "premise: verified again");
            let p2 = core.persist_plan(id, &meta).expect("held");
            assert!(
                p2.spawn.id != hold1 && !p2.reused_pending && !p2.attach_tokens.contains(&tok1) && p2.rc_token != tok1,
                "the concurrent plan honours the owed retirement: {:?} {:?}",
                p2.attach_tokens,
                p2.reused_pending
            );
        } else {
            assert!(PersistFile::update_now(id, |f| {
                f.linger_explained = true;
                true
            })
            .expect("premise: a newer write committed"));
        }
        go.send(()).expect("go");
        join_within(hook, 10, "the fallback hook");
        let disk = PersistFile::load(id);
        assert!(disk.retired_tokens.contains(&tok1) && disk.pending_token != tok1, "({leg}) the retirement reached the record on disk: {disk:?}");
        PersistFile::delete(id);
    }
}

// ───────────────── B3: the launch authorization ─────────────────

/// B3 (Astra 7), B:287 extended to CONSUME the plan: the Remote End of S1
/// decided first (no runtime yet: its disk branch); paused there, a launch
/// plan rewrites S1's record (reattach) and is INSTALLED for its spawn
/// ("after-install"; "before-install": installed only after the end). The
/// end then commits. The holder asks for the credential: REFUSED — the
/// attach client can neither attach nor create S1 — and the refused
/// client's fallback shell, speaking its rc token, never writes S1 live
/// again. Control: no end — the credential is answered. R14 dropped the
/// plan in the test; in production its spawn ran `attach --create` of the
/// ended session, and its saves named it live.
#[test]
fn a_plan_decided_before_an_end_never_reaches_the_ended_session() {
    for leg in ["after-install", "before-install", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let s1 = Uuid::new_v4();
        PersistFile { v: 0, ..live_file(s1, "a1") }.save(id);
        add_session(&core, id, 4);
        let written = capture_writes(&core, id);
        let mut end = None;
        let mut go_end = None;
        if leg != "control" {
            let ids = core.remote_end_identities(s1);
            let (at, go) = testpoint::pause_for("remote-end-decided", id);
            let c2 = core.clone();
            end = Some(std::thread::spawn(move || c2.persist_remote_ended(s1, &ids)));
            at.recv_timeout(T).expect("premise: the end decided (no runtime: the disk branch)");
            go_end = Some(go);
        }
        let mut p = core.persist_plan(id, &meta).expect("held");
        assert!(p.expect_reattach && p.spawn.id == s1, "({leg}) premise: the plan decided to reattach S1");
        let rc = p.rc_token.clone();
        p.staged.rotation = Some((rc.clone(), 0));
        let finish_end = |go: Option<std::sync::mpsc::Sender<()>>, end: Option<std::thread::JoinHandle<()>>| {
            if let (Some(go), Some(end)) = (go, end) {
                go.send(()).expect("go");
                join_within(end, 10, "the end");
                assert!(!PersistFile::load(id).session_live, "({leg}) premise: S1 is recorded ended");
            }
        };
        if leg == "after-install" {
            core.persist_install(id, 4, p, 0);
            finish_end(go_end.take(), end.take());
        } else {
            finish_end(go_end.take(), end.take());
            core.persist_install(id, 4, p, 0);
        }
        // The plan is consumed: its holder asks for the credential.
        holder_at(&core, id, 4, 0, "hauth", ACK);
        let out = text(&written);
        if leg == "control" {
            assert!(out.starts_with(pulse_hold::verbs::SECRET_PREFIX), "control: answered: {out:?}");
        } else {
            assert!(out.starts_with(pulse_hold::verbs::NOAUTH_PREFIX) && !out.contains(pulse_hold::verbs::SECRET_PREFIX), "({leg}) the ended session's credential is refused: {out:?}");
            assert!(!test_auth_answered(&core, id), "({leg})");
            // The refused client falls back to a plain shell of its own rc.
            core.persist_before_hook(id, &rc);
            let disk = PersistFile::load(id);
            assert!(!disk.session_live, "({leg}) the ended session is never recorded live again: {disk:?}");
        }
        PersistFile::delete(id);
    }
}

/// B3 (Astra 7): a plan paused after its decision (`plan-decided`) while
/// the terminal is DELETED (its record removed): the plan must abort — no
/// held launch, and no checkpoint written for the deleted terminal. R14's
/// stale commit re-read the deleted record as a default one and recorded
/// a fresh incarnation for it.
#[test]
fn a_plan_never_records_a_checkpoint_for_a_terminal_deleted_meanwhile() {
    let core = test_core();
    let id = Uuid::new_v4();
    ssh_tab(&core, id);
    let meta = core.state.lock().terminal(id).cloned().expect("meta");
    live_file(Uuid::new_v4(), "a1").save(id);
    let (at, go) = testpoint::pause_for("plan-decided", id);
    let c2 = core.clone();
    let plan = std::thread::spawn(move || c2.persist_plan(id, &meta).map(|p| p.spawn.id));
    at.recv_timeout(T).expect("premise: the plan decided");
    PersistFile::delete(id);
    go.send(()).expect("go");
    let res = join_within(plan, 10, "the plan");
    assert!(res.is_none(), "no held launch for a deleted terminal: {res:?}");
    assert!(!test_checkpoint_path(id).exists(), "no checkpoint is written for the deleted terminal");
    assert!(testpoint::trace_for(id).contains(&"checkpoint-commit"), "witness: the plan reached its commit");
}

/// Open checkpoint `id` so that nobody may READ it while the handle lives
/// (FILE_SHARE_WRITE | FILE_SHARE_DELETE — as a backup or a scanner holds
/// it). A reader that holds it right now (the system's own scanner, just
/// after a write) is waited out — bounded, by the open's own outcome.
fn deny_reads(id: Uuid) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    let deadline = Instant::now() + T;
    loop {
        match std::fs::OpenOptions::new().read(true).share_mode(0x2 | 0x4).open(test_checkpoint_path(id)) {
            Ok(f) => return f,
            Err(e) if e.raw_os_error() == Some(32) && Instant::now() < deadline => std::thread::yield_now(),
            Err(e) => panic!("premise: the checkpoint is held: {e}"),
        }
    }
}

/// B3 (Astra 7): a plan paused after its decision while another writer
/// changes the record — and the record then cannot be read: "denied" (a
/// sharing violation, as a backup or a scanner holds it) or "malformed"
/// (it does not parse). The re-read is UNREADABLE — never a first
/// creation: the plan aborts and what is on disk is left exactly as it
/// was. Control: readable — the plan decides again and reattaches.
/// WITNESS: the plan read the record again. R14 read it as a default
/// record and recorded a brand-new incarnation over the live one.
#[test]
fn an_unreadable_checkpoint_is_never_taken_for_a_first_creation() {
    for leg in ["denied", "malformed", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        ssh_tab(&core, id);
        let meta = core.state.lock().terminal(id).cloned().expect("meta");
        let s1 = Uuid::new_v4();
        live_file(s1, "a1").save(id);
        let (at, go) = testpoint::pause_for("plan-decided", id);
        let c2 = core.clone();
        let plan = std::thread::spawn(move || c2.persist_plan(id, &meta).map(|p| (p.spawn.id, p.expect_reattach)));
        at.recv_timeout(T).expect("premise: the plan decided");
        assert!(PersistFile::update_now(id, |f| {
            f.linger_explained = true;
            true
        })
        .expect("premise: another writer changed the record"));
        if leg == "malformed" {
            std::fs::write(test_checkpoint_path(id), b"{\"v\":1,\"hold_id\":").expect("premise: a torn record");
        }
        let before = std::fs::read(test_checkpoint_path(id)).expect("premise: on disk");
        let handle = (leg == "denied").then(|| deny_reads(id));
        go.send(()).expect("go");
        let res = join_within(plan, 10, "the plan");
        let reread = testpoint::trace_for(id).iter().filter(|p| **p == "checkpoint-load").count();
        drop(handle);
        assert!(reread >= 2, "({leg}) witness: the plan read the record again");
        if leg == "control" {
            assert_eq!(res, Some((s1, true)), "control: it reattaches the live session");
        } else {
            assert!(res.is_none(), "({leg}) an unreadable record decides nothing: {res:?}");
            assert_eq!(std::fs::read(test_checkpoint_path(id)).expect("on disk"), before, "({leg}) the record on disk is left exactly as it was");
        }
        PersistFile::delete(id);
    }
}

// ───────────────── B4: CLI ownership on restore and delete ─────────────────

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

/// B4 (Neon 2 R14-3, Astra 8): the record's CLI key names a record that
/// is NOT in the restored store at all (evicted, spliced away, a sidecar
/// that never had it): it is stale — never reinstated, and its removal is
/// saved. Control: a key naming the store's open record is reinstated.
/// R14 rejected only keys of ENDED records: the missing one came back.
#[test]
fn a_restored_cli_key_must_name_a_surviving_open_record() {
    for missing in [true, false] {
        let id = Uuid::new_v4();
        let open = {
            let sh = blocks::shell_id("TOKOLD");
            let mut st = blocks::BlockStore::empty();
            st.open_block_from(sh, "claude".into(), 2, 1);
            st.snapshot().save(id);
            st.recs.last().map(|r| (r.epoch, r.start_off)).expect("open")
        };
        let key = if missing { (open.0, 999) } else { open };
        let core = test_core();
        marked_restore(&core, id, key);
        let live = core.cli_blocks.lock().get(&id).copied();
        let disk = PersistFile::load(id).cli_block;
        if missing {
            assert_eq!(live, None, "a key naming no record is never reinstated");
            assert_eq!(disk, None, "and its removal is persisted");
        } else {
            assert_eq!((live, disk), (Some(open), Some(open)), "control: the open record's key is restored");
        }
        PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// B4 (Astra 8): this daemon kept CLI key K for instance "old" across a
/// link loss (its record is still open in the store). The reattach finds
/// ANOTHER instance: K is the old instance's — removed in the guarded
/// identity transition; a shutdown after the restore never records it as
/// the new instance's. Control: the same instance keeps it. R14 cleared
/// only the record's key: the retained live key was certified as the new
/// instance's.
#[test]
fn a_changed_instance_attach_drops_the_old_instances_live_cli_key() {
    for changed in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 4);
        add_journal(&core, id);
        test_install_held(&core, id, 4);
        let k = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            s.restore_tokens_all("AOUT".into(), Vec::new(), true);
            s.open_block_from(blocks::shell_id("AOUT"), "claude".into(), 3, 1);
            s.recs.last().map(|r| (r.epoch, r.start_off)).expect("open")
        };
        core.cli_blocks.lock().insert(id, k);
        let rec = PersistFile { outer_token: "AOUT".into(), cli_block: Some(k), ..live_file(Uuid::new_v4(), "old") };
        rec.save(id);
        test_edit_file(&core, id, |f| *f = rec.clone());
        if let Some(rt) = core.persist.lock().get_mut(&id) {
            rt.attached = None;
            rt.expect_reattach = true;
            rt.staged = None;
        }
        holder_at(&core, id, 4, 0, "hattach", &attach_json(false, if changed { "new" } else { "old" }, false));
        assert_eq!(test_attached(&core, id), Some(false), "premise: the reattach was processed");
        core.flush_all();
        let (live, disk) = (core.cli_blocks.lock().get(&id).copied(), PersistFile::load(id).cli_block);
        if changed {
            assert_eq!(live, None, "the old instance's live CLI key is dropped");
            assert_eq!(disk, None, "and never recorded as the new instance's");
        } else {
            assert_eq!(live, Some(k), "control: the same instance keeps its CLI key");
        }
        PersistFile::delete(id);
    }
}

/// B4 (Astra 8): the resume sidecar names CLI block A; no CLI key is held
/// (a restart); A's command FINISHED (closed by its own prompt with an exit
/// status). Its sidecar is no restore basis. Controls: still open, or
/// closed with NO status (its process tree died with the link) — valid.
/// R14 accepted the latest matching CLI command without asking whether it
/// ended.
#[test]
fn a_finished_cli_commands_sidecar_is_never_the_restore_basis() {
    for leg in ["finished", "open", "died"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let cwd = "/home/u";
        let a = {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            s.open_block_from(blocks::shell_id("T"), "claude".into(), 2, 1);
            let r = s.recs.last_mut().expect("A");
            match leg {
                "finished" => {
                    r.end_off = Some(9);
                    r.exit = Some(0);
                }
                "died" => r.end_off = Some(9),
                _ => {}
            }
            (r.epoch, r.start_off)
        };
        remote_probe::save_sidecar(id, &remote_probe::ProbeSidecar { adapter: "claude".into(), cwd: cwd.into(), block_key: a, taken_ms: 0, listings: Vec::new(), overflow: false, holder: String::new() })
            .expect("premise: A's sidecar");
        remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new(cwd));
        let mut meta = core.state.lock().terminal(id).cloned().expect("meta");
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
        assert_eq!(judged, vec![u64::from(leg != "finished")], "({leg}) a finished command's sidecar is never the basis");
        remote_probe::delete_sidecar(id);
    }
}

/// B4 (Astra 8): a CLI launch is accepted (its key installed, its sidecar
/// ownership reserved — `cli-accepted`) and paused before its blocks
/// sidecar save and M0 dispatch; the terminal is DELETED then. Resumed,
/// the dispatch finds its reservation gone: nothing is listed, no resume
/// sidecar is recreated. WITNESS: `m0-not-owned`. Control: no delete — the
/// M0 snapshot is saved. R14 reserved at the dispatch, after the delete:
/// the late listing recreated the deleted terminal's sidecar.
#[test]
fn a_cli_launch_accepted_before_a_delete_never_recreates_its_sidecar() {
    for deleted in [true, false] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        let cwd = "/home/u";
        remote_probe::test_prime_listing(&core.probe_rt, id, "claude", std::path::Path::new(cwd));
        let (at, go) = testpoint::pause_for("cli-accepted", id);
        let outcome = testpoint::arm_any(&["m0-not-owned", "m0-saved"], id);
        let c2 = core.clone();
        let exec = std::thread::spawn(move || {
            c2.track_hook_exec(id, 1, 21, "claude", Some(std::path::PathBuf::from(cwd)), blocks::HookScope::Outer);
        });
        at.recv_timeout(T).expect("premise: the CLI block was accepted");
        if deleted {
            core.delete_terminal_inner(id);
        }
        go.send(()).expect("go");
        join_within(exec, 10, "the exec hook");
        let reached = outcome.recv_timeout(T).expect("witness: the M0 dispatch decided");
        if deleted {
            assert_eq!(reached, "m0-not-owned", "the dispatch found its reservation gone");
            assert!(!remote_probe::sidecar_exists(id), "no sidecar recreated for the deleted terminal");
        } else {
            assert_eq!(reached, "m0-saved", "control: dispatched and saved");
            assert_eq!(remote_probe::load_sidecar(id).map(|s| s.block_key), Some((1, 21)), "control: the M0 snapshot is A's");
        }
        remote_probe::delete_sidecar(id);
    }
}

// ───────────────── B5: the splice's bound spawn, before any mutation ─────────────────

struct World {
    journal: Vec<u8>,
    rev: u64,
    recs: Vec<crate::state::BlockRec>,
    sidecar: Option<Vec<u8>>,
}

fn world(core: &Core, id: Uuid, j: &Arc<Mutex<super::super::journal::Journal>>) -> World {
    let (journal, rev) = {
        let j = j.lock();
        (j.tail_upto(j.absolute_len()), j.revision())
    };
    World {
        journal,
        rev,
        recs: core.blocks.lock().get(&id).map(|s| s.recs.clone()).unwrap_or_default(),
        sidecar: std::fs::read(crate::state::journals_dir().join(format!("{id}.blocks.json"))).ok(),
    }
}

/// B5 (Astra 9): a markless reattach of the same instance whose runtime is
/// NOT bound to the terminal's spawn — another spawn (5) runs ("gen"), no
/// session exists ("no-session"), or the runtime was never bound (gen 0,
/// "unbound"). Nothing durable may change: the journal bytes and revision,
/// the block records, the blocks sidecar and the client's frames are
/// exactly as before. Control: bound — the splice happens. R14 compared the
/// runtime epoch only before `j.splice`, and the generation after it.
#[test]
fn a_splice_mutates_nothing_unless_its_runtime_is_bound_to_the_spawn() {
    for leg in ["gen", "no-session", "unbound", "control"] {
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
            if leg == "unbound" {
                rt.gen = 0;
            }
        }
        {
            let mut map = core.blocks.lock();
            let s = map.entry(id).or_insert_with(blocks::BlockStore::empty);
            s.open_block_from(blocks::shell_id("T"), "make".into(), 5, 1);
            s.snapshot().save(id);
        }
        match leg {
            "gen" => {
                add_session(&core, id, 5);
            }
            "no-session" => {
                core.sessions.lock().remove(&id);
            }
            _ => {}
        }
        let (client, rx) = gui(&core);
        client.attached.lock().insert(id);
        let before = world(&core, id, &j);
        let abs = j.lock().absolute_len();
        holder_at(&core, id, 3, abs, "hattach", &attach_json(false, "i1", false));
        assert_eq!(test_attached(&core, id), Some(false), "({leg}) premise: the reattach was processed");
        assert!(testpoint::trace_for(id).contains(&"splice-session-read"), "({leg}) witness: the splice reached its admission (R16: judged before the journal)");
        let after = world(&core, id, &j);
        // The terminal's stream frames (its status is not the splice's).
        let frames = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|f| crate::protocol::read_frame::<_, D2C>(&mut std::io::Cursor::new(&f[..])).ok())
            .filter(|m| {
                matches!(m, D2C::Reset { id: x, .. } | D2C::Output { id: x, .. } | D2C::Blocks { id: x, .. } | D2C::Replay { id: x, .. } if *x == id)
            })
            .count();
        if leg == "control" {
            assert_ne!(after.rev, before.rev, "control: the journal was spliced");
            assert!(frames > 0, "control: the client is reset");
        } else {
            assert_eq!(after.journal, before.journal, "({leg}) journal bytes unchanged");
            assert_eq!(after.rev, before.rev, "({leg}) journal revision unchanged");
            assert_eq!(after.recs, before.recs, "({leg}) block records unchanged");
            assert_eq!(after.sidecar, before.sidecar, "({leg}) blocks sidecar unchanged");
            assert_eq!(frames, 0, "({leg}) no client frame");
        }
        PersistFile::delete(id);
        blocks::BlockStore::delete_sidecar(id);
    }
}

/// B5 (Astra 9): a daemon-authored append on behalf of a runtime bound to
/// another spawn (or none) writes nothing into the terminal's stream.
/// Control: bound — appended. R14 compared the epoch only.
#[test]
fn an_append_writes_only_into_the_spawn_its_runtime_is_bound_to() {
    for leg in ["gen", "unbound", "control"] {
        let core = test_core();
        let id = Uuid::new_v4();
        add_ssh_terminal(&core, id);
        add_session(&core, id, 3);
        let j = add_journal(&core, id);
        test_install_held(&core, id, 3);
        match leg {
            "gen" => {
                add_session(&core, id, 5);
            }
            "unbound" => {
                if let Some(rt) = core.persist.lock().get_mut(&id) {
                    rt.gen = 0;
                }
            }
            _ => {}
        }
        let before = world(&core, id, &j);
        core.typed_keep_screen(id, test_epoch(&core, id));
        assert!(testpoint::trace_for(id).contains(&"append-session-read"), "({leg}) witness: the append reached its admission (R16: judged before the journal)");
        let after = world(&core, id, &j);
        if leg == "control" {
            assert_ne!(after.journal, before.journal, "control: appended");
        } else {
            assert_eq!((after.journal, after.rev), (before.journal, before.rev), "({leg}) nothing appended");
        }
        PersistFile::delete(id);
    }
}

// ───────────────── B6: certify the mark while the identity restores ─────────────────

/// B6 (Opus A L3): a CREATED session whose fresh shell has not spoken a
/// hook (its identity still restoring). The journal is made durable past
/// the holder's mark: the mark IS certified on disk — and no shell
/// identity is committed (the live store's tokens are not this runtime's
/// yet). R14 certified nothing while restoring: such a session was
/// markless for life.
#[test]
fn a_restoring_identity_still_certifies_its_byte_mark() {
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 2);
    add_journal(&core, id);
    test_install_held(&core, id, 2);
    core.blocks.lock().entry(id).or_insert_with(blocks::BlockStore::empty).restore_tokens_all("STALE".into(), vec!["N1".into()], true);
    test_created_restoring(&core, id, "c1", 7, 3);
    core.persist_certify(id);
    let disk = PersistFile::load(id);
    assert_eq!((disk.inst.as_str(), disk.mark, disk.mark_off), ("c1", Some(7), Some(3)), "the byte mark is certified: {disk:?}");
    assert!(disk.outer_token.is_empty() && disk.nested_tokens.is_empty() && disk.verified_tokens.is_empty(), "no shell identity is committed: {disk:?}");
    PersistFile::delete(id);
}

// ───────────────── B7: no log line under a lock ─────────────────

/// B7 (Astra lock audit): a splice dropped for an unbound runtime, and a
/// checkpoint write that fails, write their log lines with neither the
/// terminal's runtime ownership, its journal nor the checkpoint's commit
/// guard held. R14 logged them under the owner / under the guard.
#[test]
fn splice_and_checkpoint_lines_are_logged_after_every_lock() {
    use crate::daemon::nesthook::{LOG_PROBE, LOG_SEEN};
    let core = test_core();
    let id = Uuid::new_v4();
    add_ssh_terminal(&core, id);
    add_session(&core, id, 3);
    let j = add_journal(&core, id);
    test_install_held(&core, id, 3);
    add_session(&core, id, 5);
    if let Some(rt) = core.persist.lock().get_mut(&id) {
        rt.attached = None;
        rt.file.inst = "i1".into();
    }
    let jj = j.clone();
    LOG_PROBE.with(|p| {
        *p.borrow_mut() = Some(Box::new(move || {
            let mut held = Vec::new();
            if test_rt_owner_held(id) {
                held.push("owner");
            }
            if jj.try_lock().is_none() {
                held.push("journal");
            }
            if test_checkpoint_guard_held(id) {
                held.push("checkpoint");
            }
            held
        }))
    });
    LOG_SEEN.with(|s| s.borrow_mut().clear());
    let abs = j.lock().absolute_len();
    holder_at(&core, id, 3, abs, "hattach", &attach_json(false, "i1", false));
    live_file(Uuid::new_v4(), "x").save(id);
    let path = test_checkpoint_path(id);
    privfile::test_fail_writes(&path, true);
    let failed = PersistFile::update_now(id, |f| {
        f.linger_explained = true;
        true
    });
    privfile::test_fail_writes(&path, false);
    LOG_PROBE.with(|p| *p.borrow_mut() = None);
    let seen = LOG_SEEN.with(|s| s.borrow().clone());
    assert!(failed.is_err(), "premise: the write failed");
    for want in ["splice dropped", "remote checkpoint save failed"] {
        let (_, held) = seen.iter().find(|(m, _)| m.contains(want)).unwrap_or_else(|| panic!("premise: logged {want:?}: {seen:?}"));
        assert!(held.is_empty(), "{want:?} was written with {held:?} held");
    }
    PersistFile::delete(id);
}

// ───────────────── B2, the typed lane's fallback (`typed_candidate_spoke`) ─────────────────

/// A pwsh tab (spawn 5) whose typed ssh is in front (as `r12_b1_tests`).
fn typed_tab(core: &Arc<Core>, id: Uuid, login: &str) -> Uuid {
    let port = 30000 + (id.as_u128() % 20000) as u32;
    let opener = format!("ssh -p {port} u@localhost");
    let args: Vec<String> = vec!["-p".into(), port.to_string(), "u@localhost".into()];
    let key = host_key("ssh", &args);
    crate::daemon::lockorder_tests::require_embedded_holders(&args);
    crate::daemon::lockorder_tests::add_typed_tab(core, id, &opener);
    add_session(core, id, 5);
    add_journal(core, id);
    core.nested_open.lock().insert(id);
    core.blocks.lock().entry(id).or_insert_with(|| blocks::BlockStore::load(id)).restore_tokens_all("OUT".into(), vec![login.into()], true);
    consent_set(&key, true);
    typed_session_id(id, &key)
}

/// B2 (Neon 1 F2: "the same applies in `typed_candidate_spoke`"): a typed
/// promotion falls back — its plain shell speaks with the creation token.
/// Paused right after the settlement's hold (`typed-fallback-settled`,
/// nothing written yet) the retirement is ALREADY owed (a concurrent
/// promotion applies it), and a concurrent writer commits a newer write of
/// the record — the fallback's ordered save is skipped behind it. The
/// retirement still reaches the record on disk. R14 owed it only after a
/// FAILED save, and a skipped save lost it.
#[test]
fn a_typed_fallback_retirement_is_owed_from_its_hold_and_written_to_the_record_on_disk() {
    let id = Uuid::new_v4();
    let core = test_core();
    let sid = typed_tab(&core, id, "L1");
    PersistFile::test_reset(sid);
    let ep = core.typed_episode(id, 1).expect("premise: the typed episode is in front");
    core.typed_arm(ep);
    let c = core.persist.lock().get(&id).map(|r| r.typed_new_token.clone()).unwrap_or_default();
    assert!(!c.is_empty() && PersistFile::load(sid).pending_token == c, "premise: its creation token is recorded");
    let (at, go) = testpoint::pause_for("typed-fallback-settled", id);
    let c2 = core.clone();
    let tok = c.clone();
    let hook = std::thread::spawn(move || {
        c2.on_block_event(id, 5, blocks::BlockEvent { token: tok, verb: blocks::HookVerb::Init { pid: 1, shell: "bash".into(), home: "/home/u".into(), user: "u".into() }, offset_in_chunk: 0 });
    });
    at.recv_timeout(T).expect("premise: the fallback settled in its hold, nothing written yet");
    assert!(retire_due_get(sid).iter().any(|d| d.token == c), "the retirement is owed from the settlement's hold");
    assert!(PersistFile::update_now(sid, |f| {
        f.linger_explained = true;
        true
    })
    .expect("premise: a newer write committed"));
    go.send(()).expect("go");
    join_within(hook, 10, "the fallback hook");
    let disk = PersistFile::load(sid);
    assert!(disk.retired_tokens.contains(&c) && disk.pending_token != c, "the retirement reached the record on disk: {disk:?}");
    PersistFile::delete(sid);
}
