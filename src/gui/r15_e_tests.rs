//! R15-E: the deployed predicate decides by CONTENT (a manifest of verified
//! comparisons keyed on full file identity, else a byte comparison), over
//! the whole supplied file set at the update handoff; a start under way is
//! named only while it still IS that start; a Reset of a terminal this
//! window no longer wants changes nothing; Remote End names the instance of
//! the row the user confirmed; the discard toast says each reason's own
//! text.
//! Barriers are process handles, the synchronous return of the production
//! call under test, a test hook the production connect calls, and frames
//! the GUI writes before a marker; never sleeps.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::gui::daemon_gate::tests::{fake_daemon, temp_dir, Reap};
use crate::gui::daemon_gate::{self, StartUnderWay, UpdateHeld, UpdatePending};
use crate::gui::ipc::{self, IpcClient, SpawnGate, TestPeer};
use crate::protocol::{C2D, D2C};
use crate::state::{DiscardEvent, SharedState, TerminalMeta};

// ─────────────── E1: content identity ───────────────

fn pkg(dir: &Path, exe: &[u8], ctl: &[u8]) -> std::path::PathBuf {
    let src = dir.join("pkg");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("pulse.exe"), exe).unwrap();
    std::fs::write(src.join("pulse-ctl.exe"), ctl).unwrap();
    src.join("pulse.exe")
}

fn set_mtime(p: &Path, t: SystemTime) {
    let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(t).unwrap();
}

/// Astra 14 / Neon 1 F5 / Neon 2 R14-5: a target of the SAME length and the
/// SAME write time as its source, with other bytes, is NOT deployed (R14's
/// metadata shortcut called it deployed without reading either file).
#[test]
fn same_length_and_write_time_with_other_bytes_is_not_deployed() {
    let dir = temp_dir("r15-same-meta");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join(".version"), "1.0.0").unwrap();
    let src = dir.join("src.exe");
    let dst = bin.join("pulse.exe");
    std::fs::write(&src, b"the build").unwrap();
    std::fs::write(&dst, b"the BUILD").unwrap();
    let t = std::fs::metadata(&src).unwrap().modified().unwrap();
    set_mtime(&dst, t);
    let (ms, md) = (std::fs::metadata(&src).unwrap(), std::fs::metadata(&dst).unwrap());
    assert_eq!((ms.len(), ms.modified().unwrap()), (md.len(), md.modified().unwrap()), "premise: same length and write time");
    let files = [(dst.as_path(), Some(src.as_path()))];
    assert!(!daemon_gate::is_deployed(&bin, "1.0.0", &files), "other bytes under the same length and write time: not deployed");
    assert!(!bin.join(daemon_gate::DEPLOY_MANIFEST).exists(), "and nothing vouches for them");
    // Control: the same bytes are deployed (compared, then recorded).
    std::fs::write(&dst, b"the build").unwrap();
    assert!(daemon_gate::is_deployed(&bin, "1.0.0", &files));
    assert!(bin.join(daemon_gate::DEPLOY_MANIFEST).exists(), "a verified pair is recorded");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 14 (keep launches fast, without metadata standing in for
/// identity): a deploy records its verified pairs at commit, so the next
/// boot's check reads NO content (both files are locked against every
/// reader and it still says deployed). Bytes rewritten in place with the
/// length, the file ID and the write time all kept (only the change time
/// moves) are not vouched for: compared, found different, repaired.
#[test]
fn a_verified_deployment_is_known_without_a_read_and_a_rewrite_is_not() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = temp_dir("r15-manifest");
    let current = pkg(&dir, b"exe-v3", b"ctl-v3");
    assert_eq!(crate::bin_sync_in(&dir, &current, "3.0.0"), Ok(true), "first deploy");
    let bin = dir.join("bin");
    let (exe, ctl) = (bin.join("pulse.exe"), bin.join("pulse-ctl.exe"));
    {
        let locks: Vec<std::fs::File> = [&exe, &ctl, &current, &current.with_file_name("pulse-ctl.exe")]
            .iter()
            .map(|p| std::fs::OpenOptions::new().read(true).share_mode(0).open(p).unwrap())
            .collect();
        assert!(std::fs::read(&exe).is_err() && std::fs::read(&current).is_err(), "premise: no content can be read");
        assert_eq!(crate::bin_sync_in(&dir, &current, "3.0.0"), Ok(false), "vouched for by the deploy's own verified record: nothing read");
        drop(locks);
    }
    // Same length, other bytes, written in place; the write time put back.
    let before = daemon_gate::file_key(&exe).unwrap();
    let t = std::fs::metadata(&exe).unwrap().modified().unwrap();
    std::fs::OpenOptions::new().write(true).open(&exe).unwrap().set_len(0).unwrap();
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().write(true).open(&exe).unwrap();
        f.write_all(b"EXE-V3").unwrap();
    }
    set_mtime(&exe, t);
    let after = daemon_gate::file_key(&exe).unwrap();
    assert_eq!((after.vol, &after.id, after.len, after.write), (before.vol, &before.id, before.len, before.write), "premise: volume, file ID, length and write time all kept");
    assert_ne!(after.change, before.change, "premise: the change time moved");
    assert_eq!(crate::bin_sync_in(&dir, &current, "3.0.0"), Ok(true), "not vouched for: compared, and repaired");
    assert_eq!(std::fs::read(&exe).unwrap(), b"exe-v3");
    assert_eq!(crate::bin_sync_in(&dir, &current, "3.0.0"), Ok(false), "and now deployed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 14: the update handoff's "its target is deployed" covers the
/// controller too: `.version` naming the target over pulse.exe WITHOUT
/// pulse-ctl.exe keeps holding (R14 checked pulse.exe alone).
#[test]
fn an_update_hold_waits_for_the_controller_too() {
    let dir = temp_dir("r15-hold-ctl");
    let m = UpdatePending { gen: "g1".into(), from: "1.0.0".into(), to: "2.0.0".into(), pid: 1, until: SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 100 };
    std::fs::write(dir.join(daemon_gate::UPDATE_MARKER), serde_json::to_vec(&m).unwrap()).unwrap();
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join(".version"), "2.0.0").unwrap();
    std::fs::write(bin.join("pulse.exe"), b"v2").unwrap();
    let g = daemon_gate::tests::acquire(&dir, Duration::from_secs(5)).unwrap();
    let err = g.admit().expect_err("no controller: the update's deployment is incomplete");
    assert!(err.is::<UpdateHeld>(), "{err}");
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists(), "the hold is kept");
    std::fs::write(bin.join("pulse-ctl.exe"), b"c2").unwrap();
    g.admit().expect("both there: deployed");
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "the hold is over");
    drop(g);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E2: the start's identity after the poll ───────────────

/// Astra 15: the connect found a start under way (a real admitted
/// `--daemon` stand-in, reserved in this dir and paused before its lock),
/// and that start EXITS during the poll (ended by its handle from the hook
/// the production connect runs before polling). The result does not name
/// it: no "starting (pid N)", no "end it in Task Manager (pid N)" for a
/// gone (or reused) pid.
#[test]
fn a_start_that_ends_during_the_poll_is_not_named() {
    use std::io::BufRead as _;
    static GATE: SpawnGate = SpawnGate::new();
    let dir = temp_dir("r15-stale-pid");
    let info_path = dir.join("daemon.json");
    let mut child = fake_daemon(&dir).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let pid = child.id();
    let reap = Reap::of(pid);
    // Barrier: it has been admitted (its reservation is written).
    // (The test harness prints its own lines first.)
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    // (The harness's "test … " precedes it on the same line.)
    while !line.contains("admitted") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the stand-in ended before it was admitted");
    }
    let hooked = Arc::new(AtomicBool::new(false));
    let seen: Arc<Mutex<Option<StartUnderWay>>> = Arc::default();
    {
        let (hooked, seen) = (hooked.clone(), seen.clone());
        *ipc::POLL_HOOK.lock().unwrap() = Some((
            info_path.clone(),
            Box::new(move |s: &StartUnderWay| {
                *seen.lock().unwrap() = Some(s.clone());
                // End the start by its own handle and see it exit.
                drop_child(&Reap::of(pid));
                hooked.store(true, Ordering::SeqCst);
            }),
        ));
    }
    let err = ipc::connect_or_spawn_gated(egui::Context::default(), &info_path, |_| panic!("started a service over a start under way"), &ipc::judge_record, &GATE)
        .map(drop)
        .expect_err("no service");
    *ipc::POLL_HOOK.lock().unwrap() = None;
    assert!(hooked.load(Ordering::SeqCst), "witness: the connect found the start and reached its poll");
    assert_eq!(seen.lock().unwrap().as_ref().map(|s| s.pid), Some(pid), "witness: the start found was the stand-in");
    assert!(reap.exited(), "witness: it exited during the poll");
    assert!(!err.is::<StartUnderWay>(), "a gone start is not said as under way: {err:#}");
    let said = format!("{err:#} {}", ipc::skew_notice(&err).unwrap_or_default());
    assert!(!said.contains(&pid.to_string()), "no instruction names the gone pid: {said}");
    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

fn drop_child(reap: &Reap) {
    reap.kill();
    assert!(reap.wait_exit(Duration::from_secs(10)), "the stand-in exits");
}

// ─────────────── the real GUI reducers ───────────────

fn app() -> (crate::gui::App, TestPeer, egui::Context) {
    let ctx = egui::Context::default();
    let (tx, _rx) = std::sync::mpsc::channel();
    let updates = Box::new(crate::gui::VelopackUpdateProvider::for_restore_test(temp_dir("r15-app-updates"), tx));
    let mut app = crate::gui::App::assemble(&ctx, crate::gui::Prefs::default(), None, None, updates);
    let (client, peer) = IpcClient::for_test(4242, crate::protocol::PROTO);
    app.ipc = Some(client);
    (app, peer, ctx)
}

/// Every frame delivered so far reaches the reducer (each drain call takes
/// at least one).
fn drain(app: &mut crate::gui::App, ctx: &egui::Context, frames: usize) {
    for _ in 0..frames {
        app.drain_ipc(ctx);
    }
}

/// What the GUI has sent so far (a marker Ping is sent and read back).
fn sent(app: &crate::gui::App, peer: &mut TestPeer) -> Vec<C2D> {
    app.send(C2D::Ping);
    peer.sent_before_ping()
}

fn term(id: Uuid, ev: Option<DiscardEvent>) -> TerminalMeta {
    let mut t: TerminalMeta =
        serde_json::from_value(serde_json::json!({"id": id, "name": "box", "folder": null, "kind": "Shell", "program": "ssh", "args": ["deploy@box"], "cwd": "C:\\", "last_cols": 80, "last_rows": 24}))
            .unwrap();
    t.persist = Some(crate::state::PersistStatus { discard: ev, ..Default::default() });
    t
}

fn state(terms: Vec<TerminalMeta>) -> SharedState {
    SharedState { terminals: terms, ..Default::default() }
}

/// Astra 13 (driving the real `drain_ipc` reducer): a Reset of a terminal
/// this window still wants rebuilds it and re-attaches with the Reset's
/// `sub` (control); a Reset of one it no longer wants (its last snapshot
/// dropped it, or this window asked to delete it) creates no grid, clears
/// nothing (grid, search) and re-attaches nothing (R14 did all of that
/// before the daemon could refuse).
#[test]
fn a_reset_of_a_terminal_this_window_no_longer_wants_changes_nothing() {
    let (mut app, mut peer, ctx) = app();
    let (t, u) = (Uuid::new_v4(), Uuid::new_v4());
    peer.deliver(D2C::Snapshot { state: state(vec![term(t, None), term(u, None)]) });
    drain(&mut app, &ctx, 2);
    let attached: Vec<Uuid> = sent(&app, &mut peer).into_iter().filter_map(|m| if let C2D::Attach { id, .. } = m { Some(id) } else { None }).collect();
    assert!(attached.contains(&t) && attached.contains(&u), "premise: both attached: {attached:?}");
    // R16-E: each attach is answered as the daemon answers it (Replay,
    // then StreamPos): a Reset that arrived before it would be superseded.
    for id in [t, u] {
        peer.deliver(D2C::Replay { id, bytes: b"HELLO GRID\r\n".to_vec() });
        peer.deliver(D2C::StreamPos { id, off: 0 });
    }
    drain(&mut app, &ctx, 5);
    let digest = |app: &crate::gui::App, id: Uuid| app.terms.get(&id).map(|b| b.grid_digest());
    let hello_u = digest(&app, u).unwrap();

    // Control: wanted. Re-attached with the Reset's sub; rebuilt (R16-E:
    // when the re-attach's Replay arrives).
    let hello_t = digest(&app, t).unwrap();
    peer.deliver(D2C::Reset { id: t, sub: 7 });
    drain(&mut app, &ctx, 2);
    let msgs = sent(&app, &mut peer);
    peer.deliver(D2C::Replay { id: t, bytes: b"NEW\r\n".to_vec() });
    peer.deliver(D2C::StreamPos { id: t, off: 0 });
    drain(&mut app, &ctx, 3);
    assert_ne!(digest(&app, t).unwrap(), hello_t, "control: the wanted terminal's grid is rebuilt");
    assert!(msgs.iter().any(|m| matches!(m, C2D::Reattach { id, sub: 7, .. } if *id == t)), "control: re-attached with sub 7: {msgs:?}");

    // This window asked to delete u (the modal's action records it): the
    // Reset that was already queued changes nothing.
    app.deleting.insert(u);
    app.selected = Some(u);
    app.search = Some(crate::gui::SearchState::new());
    peer.deliver(D2C::Reset { id: u, sub: 8 });
    drain(&mut app, &ctx, 2);
    assert_eq!(digest(&app, u), Some(hello_u.clone()), "the grid of a terminal being deleted is kept");
    assert!(app.search.is_some(), "its search is kept");
    let msgs = sent(&app, &mut peer);
    assert!(!msgs.iter().any(|m| matches!(m, C2D::Reattach { .. } | C2D::Attach { .. })), "nothing re-attached: {msgs:?}");

    // Its snapshot drops u; a late Reset of it resurrects nothing.
    peer.deliver(D2C::Snapshot { state: state(vec![term(t, None)]) });
    drain(&mut app, &ctx, 2);
    assert!(!app.terms.contains_key(&u) && app.deleting.is_empty(), "premise: u is gone here");
    peer.deliver(D2C::Reset { id: u, sub: 9 });
    drain(&mut app, &ctx, 2);
    assert!(!app.terms.contains_key(&u), "no grid is created for a deleted terminal");
    let msgs = sent(&app, &mut peer);
    assert!(!msgs.iter().any(|m| matches!(m, C2D::Reattach { .. } | C2D::Attach { .. })), "nothing re-attached: {msgs:?}");
}

/// B2 item 5 x E (Astra 11, Neon 1 F6): the toast says each reason's own
/// text through the real snapshot reducer; `write-failed` never says "its
/// shell was not confirmed"; several reasons are each said once; an unknown
/// reason claims nothing about the shell.
#[test]
fn the_discard_toast_says_each_reason() {
    let (mut app, _peer, _ctx) = app();
    let t = Uuid::new_v4();
    let ev = |serial: u64, reason: &str| Some(DiscardEvent { episode: serial, serial, delta: 2, total: 2, reason: reason.into() });
    // The snapshot reducer (`drain_ipc`'s Snapshot arm calls exactly this).
    let snap = |app: &mut crate::gui::App, e: Option<DiscardEvent>| app.apply_snapshot(state(vec![term(t, e)]));
    snap(&mut app, None);
    let texts = |app: &crate::gui::App| app.toasts.texts();
    snap(&mut app, ev(1, "write-failed"));
    let (title, detail) = texts(&app).last().cloned().expect("toasted");
    assert_eq!(title, "2 keystrokes were not delivered");
    assert!(detail.iter().any(|l| l == "writing it to the terminal failed"), "{detail:?}");
    assert!(!detail.iter().any(|l| l.contains("shell was not confirmed")), "write-failed never claims the shell: {detail:?}");
    snap(&mut app, ev(2, "unowned"));
    let (_, detail) = texts(&app).last().cloned().unwrap();
    assert!(detail.iter().any(|l| l == "its shell was not confirmed"), "{detail:?}");
    snap(&mut app, ev(3, "owner-left, write-failed,owner-left"));
    let (_, detail) = texts(&app).last().cloned().unwrap();
    assert_eq!(detail.iter().filter(|l| *l == "the shell it was typed for had exited").count(), 1, "{detail:?}");
    assert!(detail.iter().any(|l| l == "writing it to the terminal failed"), "{detail:?}");
    snap(&mut app, ev(4, "some-future-reason"));
    let (_, detail) = texts(&app).last().cloned().unwrap();
    assert!(detail.iter().any(|l| l == "it could not be delivered safely") && !detail.iter().any(|l| l.contains("shell")), "{detail:?}");
    assert_eq!(texts(&app).len(), 4, "one toast per event");
}

// ─────────────── E4: Remote End names the row's instance ───────────────

/// Astra 5 (E's half, with B1): the End request of a confirmed row carries
/// the holder instance that row showed (from the holder's own `ls` record,
/// classified by the daemon's production classifier); a row whose record
/// names none carries None (the daemon then never sends an unqualified
/// kill: B's contract).
#[test]
fn remote_end_names_the_instance_of_the_row_confirmed() {
    let tab = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let lines = vec![
        serde_json::json!({"id": a, "holder": 10, "inst": "aa11", "attached": false}).to_string(),
        serde_json::json!({"id": b, "holder": 11, "attached": true}).to_string(),
    ];
    let rows = crate::daemon::persist::classify_sessions(&lines, &std::collections::HashMap::new(), |_| false);
    assert_eq!(rows.len(), 2);
    match crate::gui::modals::remote_end_for(tab, &rows[0]) {
        C2D::RemoteEnd { id, session, inst } => {
            assert_eq!((id, session.as_str(), inst.as_deref()), (tab, a.to_string().as_str(), Some("aa11")));
        }
        other => panic!("{other:?}"),
    }
    match crate::gui::modals::remote_end_for(tab, &rows[1]) {
        C2D::RemoteEnd { inst, .. } => assert_eq!(inst, None, "no instance listed: none claimed"),
        other => panic!("{other:?}"),
    }
}

/// R15-E measurement (run by hand, `--ignored --nocapture`): the deployed
/// predicate over GUI-boot-sized executables (this test binary, copied
/// fresh, as source and target, twice): the first check compares and
/// records, the next is vouched for by identity alone.
#[test]
#[ignore]
fn measure_the_deployed_check_at_boot_scale() {
    let dir = temp_dir("r15-measure");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join(".version"), "9.9.9").unwrap();
    let me = std::env::current_exe().unwrap();
    let (s1, s2, d1, d2) = (dir.join("pulse.exe"), dir.join("pulse-ctl.exe"), bin.join("pulse.exe"), bin.join("pulse-ctl.exe"));
    for (s, d) in [(&s1, &d1), (&s2, &d2)] {
        std::fs::copy(&me, s).unwrap();
        std::fs::copy(s, d).unwrap();
    }
    let files = [(d1.as_path(), Some(s1.as_path())), (d2.as_path(), Some(s2.as_path()))];
    let size = std::fs::metadata(&s1).unwrap().len();
    for pass in ["compare+record (fresh files)", "vouched", "vouched"] {
        let t = std::time::Instant::now();
        assert!(daemon_gate::is_deployed(&bin, "9.9.9", &files));
        println!("measure: 2 x {:.1} MB, {pass}: {:.2} ms", size as f64 / 1e6, t.elapsed().as_secs_f64() * 1000.0);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
