//! R14-E: a start is settled only by a record of ITS OWN identity (pid and
//! creation time, stamped by its publisher), one deployed predicate over the
//! files actually supplied (checked before anything is stopped; every file
//! must succeed before the commit; a malformed update record is
//! unverifiable), a start under way that is SAID by its pid and age (and
//! escalates; its cause kept across retries), the discard toast from the
//! daemon's structured event, and the typed lane's session list offered only
//! when the service advertises the lane.
//! Barriers are process handles, the synchronous return of the production
//! call under test, and files the production code writes; never sleeps.

use std::path::Path;
use std::process::Child;
use std::time::{Duration, SystemTime};

use crate::gui::daemon_gate::tests::{acquire, fake_daemon, temp_dir, Reap};
use crate::gui::daemon_gate::{self, Ack, StartUnderWay, UpdateHeld, UpdatePending, ACK_WAIT};
use crate::gui::ipc::{self, SpawnGate};
use crate::gui::r11_e_tests::{fake_daemon_now, stop_fake};
use crate::protocol::DaemonInfo;
use crate::state::{DiscardEvent, TerminalMeta};

fn reservations(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with(daemon_gate::RESERVE_PREFIX))
        .collect()
}

fn own() -> (u32, u64) {
    (std::process::id(), daemon_gate::self_created().expect("own creation time"))
}

/// Start a fake service under `dir` through the production starter.
fn started(dir: &Path, cmd: &mut std::process::Command) -> u32 {
    let held = acquire(dir, Duration::from_secs(10)).unwrap();
    assert_eq!(daemon_gate::spawn_acked(&held, cmd, ACK_WAIT).unwrap(), Ack::Ready);
    drop(held);
    record(dir).pid
}

fn record(dir: &Path) -> DaemonInfo {
    serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).unwrap()
}

// ─────────────── E1: the start identity ───────────────

/// Astra 11: a start reserved while the old `daemon.json` could not be read
/// (R13: `prior_token: None`, "no baseline") is NOT settled by an older
/// record naming its pid (a previous holder of a reused pid), nor by one of
/// its pid with another creation time. Only the record its own publisher
/// stamped settles it.
#[test]
fn an_old_record_of_the_same_pid_settles_no_start() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("r14-identity");
    let info_path = dir.join("daemon.json");
    let (pid, created) = own();
    // The old record exists and cannot be read while the start reserves.
    daemon_gate::write_record(&info_path, br#"{"port":1,"token":"older","pid":1,"proto":1}"#).unwrap();
    let locked = std::fs::OpenOptions::new().read(true).share_mode(0).open(&info_path).unwrap();
    assert!(std::fs::read(&info_path).is_err(), "premise: the baseline is unreadable while it reserves");
    let path = daemon_gate::reserve_self(&dir).unwrap();
    drop(locked);
    // The old record now names this pid (Windows reused it): readable, a
    // token other than anything the reservation could have seen.
    daemon_gate::write_record(&info_path, format!(r#"{{"port":1,"token":"older","pid":{pid},"proto":1}}"#).as_bytes()).unwrap();
    let s = daemon_gate::live_starts(&dir);
    assert_eq!(s.pending.iter().map(|p| p.pid).collect::<Vec<_>>(), vec![pid], "still under way: {:?}", s.pending);
    assert!(path.exists(), "the reservation of a live, unpublished start is kept");
    // Its pid, another process's creation time: not it either.
    daemon_gate::write_record(&info_path, format!(r#"{{"port":1,"token":"x","pid":{pid},"proto":1,"created":{}}}"#, created + 1).as_bytes()).unwrap();
    assert_eq!(daemon_gate::live_starts(&dir).pending.len(), 1, "another creation time settles nothing");
    assert!(path.exists());
    // The start publishes (its own identity, stamped): settled.
    daemon_gate::publish_record(&info_path, &DaemonInfo { port: 1, token: "mine".into(), pid, proto: 1 }).unwrap();
    let s = daemon_gate::live_starts(&dir);
    assert!(s.pending.is_empty() && s.blocked.is_empty(), "{:?} {:?}", s.pending, s.blocked);
    assert!(!path.exists(), "a published start's reservation is removed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 11 (the starter's side): a child whose pid an OLDER record names
/// (written after the spawn, with no baseline before it) is not acked Ready;
/// only its own stamped record would be. It is ended at the bound, and the
/// reason says what was seen.
#[test]
fn a_starters_ack_needs_its_childs_own_record() {
    let dir = temp_dir("r14-ack-identity");
    let held = acquire(&dir, Duration::from_secs(10)).unwrap();
    let mut stdin = None;
    let mut reap = None;
    let ack = daemon_gate::spawn_acked_with(
        &held,
        &mut fake_daemon(&dir),
        Duration::from_millis(1500),
        |child: &mut Child| {
            reap = Some(Reap::of(child.id()));
            // Paused before its lock for as long as this pipe is open.
            stdin = child.stdin.take();
            daemon_gate::write_record(&dir.join("daemon.json"), format!(r#"{{"port":1,"token":"older","pid":{},"proto":1}}"#, child.id()).as_bytes())
                .unwrap();
        },
        &|c: &mut Child| c.kill(),
    )
    .unwrap();
    let Ack::Killed(reason) = ack else { panic!("an older record of its pid acked it: {ack:?}") };
    assert!(reason.contains("not this start's process"), "{reason}");
    assert!(reap.as_ref().unwrap().exited());
    drop(stdin);
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E2: one deployed predicate ───────────────

fn pkg(dir: &Path, exe: &[u8], ctl: &[u8]) -> Vec<crate::DeployCopy> {
    let src = dir.join("pkg");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("pulse.exe"), exe).unwrap();
    std::fs::write(src.join("pulse-ctl.exe"), ctl).unwrap();
    let bin = dir.join("bin");
    vec![
        crate::DeployCopy { src: src.join("pulse.exe"), dst: bin.join("pulse.exe") },
        crate::DeployCopy { src: src.join("pulse-ctl.exe"), dst: bin.join("pulse-ctl.exe") },
    ]
}

fn bin(dir: &Path, exe: Option<&[u8]>, ctl: Option<&[u8]>, version: Option<&str>) {
    let b = dir.join("bin");
    std::fs::create_dir_all(&b).unwrap();
    for (name, bytes) in [("pulse.exe", exe), ("pulse-ctl.exe", ctl)] {
        match bytes {
            Some(x) => std::fs::write(b.join(name), x).unwrap(),
            None => {
                let _ = std::fs::remove_file(b.join(name));
            }
        }
    }
    match version {
        Some(v) => std::fs::write(b.join(".version"), v).unwrap(),
        None => {
            let _ = std::fs::remove_file(b.join(".version"));
        }
    }
}

fn read(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

/// Astra 12: a second install of what bin\ already holds (every supplied
/// file, byte for byte, and its version committed) stops NOTHING (R13
/// quiesced the correct service first). A deployment whose controller
/// differs is not deployed: it is stopped, replaced and committed.
#[test]
fn a_second_install_of_the_same_deployment_stops_nothing() {
    let dir = temp_dir("r14-install-same");
    let copies = pkg(&dir, b"v1", b"c1");
    bin(&dir, Some(b"v1"), Some(b"c1"), Some("1.0.0"));
    let pid = started(&dir, &mut fake_daemon_now(&dir));
    let service = Reap::of(pid);
    let got = crate::install_in(&dir, "1.0.0", &copies, &mut fake_daemon_now(&dir), &|| panic!("stopped and replaced an already-correct deployment"))
        .unwrap();
    // The install has returned (synchronously): had it quiesced, the
    // service would have received Shutdown by now.
    assert_eq!(got, crate::Installed::AlreadyDeployed(Ack::Exited), "the extra start lost to the running service");
    assert!(!dir.join("shutdown-received").exists(), "the correct service was asked to stop");
    assert!(!service.exited(), "the correct service runs");
    // Its controller differs from the one supplied: not deployed.
    bin(&dir, Some(b"v1"), Some(b"c0"), Some("1.0.0"));
    let got = crate::install_in(&dir, "1.0.0", &copies, &mut fake_daemon_now(&dir), &|| {}).unwrap();
    assert_eq!(got, crate::Installed::Deployed(Ack::Ready));
    assert!(dir.join("shutdown-received").exists(), "the old service was stopped for the repair");
    assert!(service.wait_exit(Duration::from_secs(10)));
    assert_eq!(read(&dir.join("bin").join("pulse-ctl.exe")).as_deref(), Some(&b"c1"[..]));
    assert_eq!(std::fs::read_to_string(dir.join("bin").join(".version")).unwrap(), "1.0.0");
    stop_fake(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 12: bin-sync's "already deployed" covers the controller it would
/// supply (R13 checked only pulse.exe and the version string, so a missing
/// or different pulse-ctl.exe was never repaired), and a same-version
/// pulse.exe of other bytes is repaired too.
#[test]
fn bin_sync_repairs_a_deployment_missing_a_supplied_file() {
    let dir = temp_dir("r14-binsync-ctl");
    let copies = pkg(&dir, b"v2", b"c2");
    let current = copies[0].src.clone();
    bin(&dir, Some(b"v2"), None, Some("2.0.0"));
    assert_eq!(crate::bin_sync_in(&dir, &current, "2.0.0"), Ok(true), "the controller it supplies is missing: not deployed");
    assert_eq!(read(&dir.join("bin").join("pulse-ctl.exe")).as_deref(), Some(&b"c2"[..]));
    assert_eq!(crate::bin_sync_in(&dir, &current, "2.0.0"), Ok(false), "now it is");
    bin(&dir, Some(b"v2-other-build"), Some(b"c2"), Some("2.0.0"));
    assert_eq!(crate::bin_sync_in(&dir, &current, "2.0.0"), Ok(true), "same version, other bytes: repaired");
    assert_eq!(read(&dir.join("bin").join("pulse.exe")).as_deref(), Some(&b"v2"[..]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 12: every file the deploy supplies must succeed before
/// `.version` is committed (R13's install only warned when pulse-ctl.exe
/// failed, and committed).
#[test]
fn an_install_whose_controller_copy_fails_commits_nothing() {
    let dir = temp_dir("r14-install-ctl-fails");
    let mut copies = pkg(&dir, b"v1", b"c1");
    let not_a_file = dir.join("pkg").join("ctl-is-a-dir");
    std::fs::create_dir_all(&not_a_file).unwrap();
    copies[1].src = not_a_file;
    bin(&dir, Some(b"v0"), Some(b"c0"), Some("0.9.0"));
    let err = crate::install_in(&dir, "1.0.0", &copies, &mut fake_daemon_now(&dir), &|| {}).expect_err("an incomplete deployment is a failure");
    assert!(format!("{err:#}").contains("pulse-ctl.exe not copied"), "{err:#}");
    assert!(!dir.join("bin").join(".version").exists(), "no version is claimed over an incomplete deployment");
    assert!(!dir.join("daemon.json").exists(), "and nothing was started");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 12: an update record that does not parse is UNVERIFIABLE (R13
/// removed it as settled): starts and deploys wait while any handoff could
/// still hold (judged by when it was written), and only then is it removed.
#[test]
fn a_malformed_update_record_holds_until_any_handoff_would_have_ended() {
    let dir = temp_dir("r14-corrupt-marker");
    let marker = dir.join(daemon_gate::UPDATE_MARKER);
    std::fs::write(&marker, b"{\"gen\":\"g1\",\"fr").unwrap();
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let err = g.admit().expect_err("a malformed record holds starts");
    assert!(err.is::<UpdateHeld>() && err.to_string().contains("does not parse"), "{err}");
    assert!(g.may_deploy("2.0.0").is_err(), "and deploys");
    drop(g);
    assert!(marker.exists(), "kept");
    let copies = pkg(&dir, b"v2", b"c2");
    assert!(crate::bin_sync_in(&dir, &copies[0].src, "2.0.0").is_err(), "bin-sync waits too");
    // Written longer ago than any handoff can hold: removed, starts open.
    let old = SystemTime::now() - daemon_gate::UPDATE_HANDOFF_MAX - Duration::from_secs(10);
    std::fs::OpenOptions::new().write(true).open(&marker).unwrap().set_modified(old).unwrap();
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    g.admit().expect("past every handoff's bound it holds nothing");
    assert!(!marker.exists(), "and is removed");
    drop(g);
    // The pure verdict, at its edges.
    let now = SystemTime::now();
    assert!(daemon_gate::corrupt_marker_holds(None, now), "an unreadable write time holds");
    assert!(daemon_gate::corrupt_marker_holds(Some(now - Duration::from_secs(5)), now));
    assert!(!daemon_gate::corrupt_marker_holds(Some(now - daemon_gate::UPDATE_HANDOFF_MAX), now));
    assert!(daemon_gate::corrupt_marker_holds(Some(now + Duration::from_secs(5)), now), "slightly ahead: holds");
    assert!(!daemon_gate::corrupt_marker_holds(Some(now + daemon_gate::UPDATE_HANDOFF_MAX + Duration::from_secs(1)), now), "a clock far behind: not for ever");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 12: an update's target is deployed only when its executable is
/// there too (R13 took the version string alone): `.version` naming the
/// target over a missing pulse.exe keeps holding.
#[test]
fn an_update_target_is_deployed_only_with_its_executable() {
    let dir = temp_dir("r14-hold-exe");
    let m = UpdatePending { gen: "g1".into(), from: "1.0.0".into(), to: "2.0.0".into(), pid: 1, until: SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 100 };
    std::fs::write(dir.join(daemon_gate::UPDATE_MARKER), serde_json::to_vec(&m).unwrap()).unwrap();
    bin(&dir, None, None, Some("2.0.0"));
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let err = g.admit().expect_err("a version claim over no executable is not deployed");
    assert!(err.is::<UpdateHeld>(), "{err}");
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists());
    bin(&dir, Some(b"v2"), None, Some("2.0.0"));
    g.admit().expect("deployed now");
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "the hold is over");
    drop(g);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E3: a start under way is said ───────────────

/// Astra 13 / Opus A / Neon 1 R13-5 / Neon 2 F4: the production connect
/// that finds a start under way (reserved, alive, unpublished: here this
/// very test process) launches nothing, and when the service has not come
/// up by the end of its poll it reports THAT start, by pid, said by the GUI
/// as "starting (pid N, Xs)" (R13: "could not reach the daemon after
/// launching it", the generic banner).
#[test]
fn a_start_under_way_is_said_by_its_pid_never_as_launched_here() {
    static GATE: SpawnGate = SpawnGate::new();
    let dir = temp_dir("r14-under-way");
    let (pid, created) = own();
    daemon_gate::reserve_self(&dir).unwrap();
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &dir.join("daemon.json"),
        |_| panic!("started a service over a start under way"),
        &ipc::judge_record,
        &GATE,
    )
    .map(drop)
    .expect_err("no service");
    let s = err.downcast_ref::<StartUnderWay>().unwrap_or_else(|| panic!("said as the start under way: {err:#}"));
    assert_eq!((s.pid, s.created), (pid, created));
    // The start under way is THIS test process, whose age the test cannot
    // choose (R14 integration: a sequential or slow run reaches the 30 s
    // escalation — "not responding" — which the GUI rule says is right).
    // The age is bracketed around the notice; only an age straddling the
    // threshold may read either way.
    let young_before = daemon_gate::age_of(created, daemon_gate::filetime_now()) < daemon_gate::START_PATIENCE;
    let notice = ipc::skew_notice(&err).expect("said, not the generic banner");
    let young_after = daemon_gate::age_of(created, daemon_gate::filetime_now()) < daemon_gate::START_PATIENCE;
    let starting = notice.contains(&format!("is starting (pid {pid}, "));
    let escalated = notice.contains(&format!("(pid {pid}) is not responding"));
    match (young_before, young_after) {
        (true, true) => assert!(starting, "under its patience: starting: {notice}"),
        (false, false) => assert!(escalated, "past its patience: escalated: {notice}"),
        _ => assert!(starting || escalated, "at the threshold, either: {notice}"),
    }
    assert!(!format!("{err:#} {notice}").contains("launch"), "never claims this caller launched it: {err:#}");
    assert_eq!(reservations(&dir).len(), 1, "the reservation is kept");
    let _ = std::fs::remove_dir_all(&dir);
}

/// R14-E: the cause survives a retry that fails otherwise (here: the start
/// that was waited for, still alive and unpublished, while this connect's
/// own attempt fails) and is dropped once that start has published or is
/// gone.
#[test]
fn the_cause_of_a_start_under_way_is_kept_across_retries() {
    static GATE: SpawnGate = SpawnGate::new();
    let dir = temp_dir("r14-keep-cause");
    let info_path = dir.join("daemon.json");
    let (pid, created) = own();
    let watch = StartUnderWay { pid, created, text: "seen".into() };
    let fail = |_: &daemon_gate::GateHeld| -> anyhow::Result<()> { anyhow::bail!("this connect's own start failed") };
    let err = ipc::connect_or_spawn_watching(egui::Context::default(), &info_path, fail, &ipc::judge_record, &GATE, Some(&watch))
        .map(drop)
        .expect_err("no service");
    assert_eq!(err.downcast_ref::<StartUnderWay>().map(|s| s.pid), Some(pid), "still that start: {err:#}");
    // Gone (another process's creation time at that pid): the failure is
    // what it is.
    let gone = StartUnderWay { created: created + 1, ..watch.clone() };
    let err = ipc::connect_or_spawn_watching(egui::Context::default(), &info_path, fail, &ipc::judge_record, &GATE, Some(&gone))
        .map(drop)
        .expect_err("no service");
    assert!(!err.is::<StartUnderWay>() && err.to_string().contains("own start failed"), "{err:#}");
    // Published (its own stamped record; its port answers nothing): not
    // under way any more.
    daemon_gate::publish_record(&info_path, &DaemonInfo { port: 1, token: "t".into(), pid, proto: crate::protocol::PROTO }).unwrap();
    let err = ipc::connect_or_spawn_watching(egui::Context::default(), &info_path, fail, &ipc::judge_record, &GATE, Some(&watch))
        .map(drop)
        .expect_err("no service");
    assert!(!err.is::<StartUnderWay>(), "{err:#}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// R14-E (pure): the banner's line: the start's pid and age, escalating at
/// `START_PATIENCE` to "not responding: end it in Task Manager"; the
/// generic line otherwise; and what a connect's result leaves as the start
/// the GUI says.
#[test]
fn a_start_under_way_escalates_after_its_patience() {
    let s = StartUnderWay { pid: 4242, created: 1_000_000_000, text: String::new() };
    let at = |secs: u64| s.created + secs * 10_000_000;
    let (line, danger) = crate::gui::disconnected_line(Some(&s), at(12));
    assert_eq!(line, "The Pulse service is starting (pid 4242, 12s)\u{2026}");
    assert!(!danger);
    let (line, danger) = crate::gui::disconnected_line(Some(&s), at(29));
    assert!(!danger && line.contains("29s"), "{line}");
    let (line, danger) = crate::gui::disconnected_line(Some(&s), at(30));
    assert!(danger, "escalated at the patience bound");
    assert!(line.contains("(pid 4242) is not responding") && line.contains("End it in Task Manager (pid 4242)"), "{line}");
    assert!(!line.contains("launch"));
    let (line, danger) = crate::gui::disconnected_line(None, at(30));
    assert!(danger && line.starts_with("Daemon unreachable"), "{line}");
    assert_eq!(crate::gui::starting_after::<()>(&Err(s.clone().into())), Some(s.clone()));
    assert_eq!(crate::gui::starting_after::<()>(&Err(anyhow::anyhow!("other"))), None);
    assert_eq!(crate::gui::starting_after(&Ok(())), None);
    assert_eq!(daemon_gate::age_of(10, 5), Duration::ZERO, "a creation time ahead of now is no age");
}

// ─────────────── E4: the discard toast ───────────────

fn term(id: uuid::Uuid, ev: Option<DiscardEvent>) -> TerminalMeta {
    let mut t: TerminalMeta =
        serde_json::from_value(serde_json::json!({"id": id, "name": "t", "folder": null, "kind": "Shell", "program": "ssh", "args": ["deploy@box"], "cwd": "C:\\"}))
            .unwrap();
    t.persist = Some(crate::state::PersistStatus { discard: ev, ..Default::default() });
    t
}

fn ev(episode: u64, serial: u64, delta: u64, total: u64) -> Option<DiscardEvent> {
    Some(DiscardEvent { episode, serial, delta, total, reason: "unowned".into() })
}

/// Astra 14 / Neon 1 R13-2 / Neon 2 F1: the toast says each event's own
/// count. `3, 3, 1` (one episode, three flushes) toasts 3, 3, 1 (R13
/// suppressed the second and underflowed on the third); a new episode with
/// a SMALLER total is news; events missed between snapshots are summed by
/// the episode's total; a repeat, an absence (expiry) and a reconnect to the
/// same daemon say nothing; a new daemon run starts from nothing seen; the
/// GUI's first snapshot is not news.
#[test]
fn discards_are_toasted_by_their_own_counts() {
    use crate::gui::discard_news;
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let amounts = |v: Vec<(uuid::Uuid, u64, String)>| v.into_iter().map(|(id, n, _)| (id, n)).collect::<Vec<_>>();
    let mut seen = None;
    // The GUI's first snapshot: a discard from before it is not news.
    assert!(discard_news(&mut seen, 7, &[term(b, ev(1, 1, 4, 4)), term(a, None)]).is_empty());
    // 3, 3, 1 on terminal a.
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(a, ev(1, 1, 3, 3))])), vec![(a, 3)]);
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(a, ev(1, 2, 3, 6))])), vec![(a, 3)]);
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(a, ev(1, 3, 1, 7))])), vec![(a, 1)]);
    // A repeat (reconnect to the same daemon), then an absence (expiry):
    // nothing, and nothing is forgotten.
    assert!(discard_news(&mut seen, 7, &[term(a, ev(1, 3, 1, 7))]).is_empty());
    assert!(discard_news(&mut seen, 7, &[term(a, None)]).is_empty());
    assert!(discard_news(&mut seen, 7, &[term(a, ev(1, 3, 1, 7))]).is_empty());
    // A new episode, smaller than the last total: news.
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(a, ev(2, 4, 2, 2))])), vec![(a, 2)]);
    // Two events missed between snapshots (serial 5 unseen): the episode's
    // discards since the seen one.
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(a, ev(2, 6, 1, 9))])), vec![(a, 7)]);
    // b's seeded event, then its next.
    assert_eq!(amounts(discard_news(&mut seen, 7, &[term(b, ev(1, 2, 5, 9))])), vec![(b, 5)]);
    // A new daemon run: serials restart; its discards are news.
    assert_eq!(amounts(discard_news(&mut seen, 8, &[term(a, ev(1, 1, 1, 1))])), vec![(a, 1)]);
    // The pure amount never underflows and never reports an old event.
    let s = ev(3, 9, 5, 5).unwrap();
    assert_eq!(crate::gui::discard_amount(Some(&s), &ev(3, 9, 5, 5).unwrap()), None);
    assert_eq!(crate::gui::discard_amount(Some(&s), &ev(3, 11, 2, 1).unwrap()), Some(2), "a total that went down falls back to the event's own delta");
}

// ─────────────── E5: the typed lane's session list ───────────────

/// Astra 15 / Neon 1 R13-6: the service advertises its effective typed-ssh
/// lane in its record (its own `PULSE_TYPED_LANE`), the production connect
/// carries it, and "Sessions on this host" is offered for a TYPED ssh only
/// when it is on (a Pulse ssh terminal always).
#[test]
fn the_typed_lane_session_list_follows_the_services_lane() {
    static GATE: SpawnGate = SpawnGate::new();
    let typed: TerminalMeta = {
        let mut t: TerminalMeta =
            serde_json::from_value(serde_json::json!({"id": uuid::Uuid::new_v4(), "name": "t", "folder": null, "kind": "Shell", "program": "pwsh.exe", "args": [], "cwd": "C:\\"}))
                .unwrap();
        t.nested_chain = Some(crate::state::NestedChain { cmds: vec!["ssh deploy@box".into()], ..Default::default() });
        t
    };
    let pulse_ssh = term(uuid::Uuid::new_v4(), None);
    for (on, env) in [(false, None), (true, Some("1")), (false, Some("true"))] {
        let dir = temp_dir("r14-lane");
        let mut cmd = fake_daemon_now(&dir);
        match env {
            Some(v) => cmd.env("PULSE_TYPED_LANE", v),
            None => cmd.env_remove("PULSE_TYPED_LANE"),
        };
        started(&dir, &mut cmd);
        let client = ipc::connect_or_spawn_gated(egui::Context::default(), &dir.join("daemon.json"), |_| panic!("connects to the running one"), &ipc::judge_record, &GATE)
            .expect("connected");
        assert_eq!(client.typed_lane, on, "PULSE_TYPED_LANE={env:?}");
        assert_eq!(crate::gui::reaches_ssh_host(&typed, client.typed_lane), on, "a typed ssh's session list, lane {on}");
        assert!(crate::gui::reaches_ssh_host(&pulse_ssh, client.typed_lane), "a Pulse ssh terminal always");
        drop(client);
        stop_fake(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
    // An older record (no field) reads off.
    let rec: daemon_gate::ServiceRecord = serde_json::from_str(r#"{"port":1,"token":"t","pid":1,"proto":1}"#).unwrap();
    assert!(!rec.typed_lane && rec.created.is_none());
}

/// R14 (integration, performance): `is_deployed` runs at every GUI boot
/// (bin-sync's pre-check) over pulse.exe + pulse-ctl.exe (28.6 MB each
/// side). A deployed copy keeps its source's write time, so the same length
/// and write time decides it WITHOUT reading either file (measured: the
/// streamed compare took 696 ms on a first read of fresh executables). The
/// pin: with the deployed copy locked against every reader, the predicate
/// still says deployed when length and write time match; with another write
/// time it must read, cannot, and says not deployed (as an unreadable file
/// always did). Bytes that differ under a different write time are still
/// caught.
#[test]
fn a_deployed_copy_is_known_by_its_length_and_write_time_without_a_read() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let dir = temp_dir("r14-int-deployed-fast");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join(".version"), "1.0.0").unwrap();
    let src = dir.join("src.exe");
    std::fs::write(&src, b"the build").unwrap();
    let dst = bin.join("pulse.exe");
    std::fs::copy(&src, &dst).unwrap();
    let same_time = || std::fs::metadata(&src).unwrap().modified().unwrap() == std::fs::metadata(&dst).unwrap().modified().unwrap();
    assert!(same_time(), "premise: a copy keeps its source's write time");
    let files = [(dst.as_path(), Some(src.as_path()))];
    {
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&dst).unwrap();
        assert!(std::fs::read(&dst).is_err(), "premise: nobody else can read the deployed copy");
        assert!(daemon_gate::is_deployed(&bin, "1.0.0", &files), "same length and write time: deployed, nothing read");
    }
    // Another write time: compared byte for byte.
    std::fs::write(&dst, b"the BUILD").unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
    f.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
    drop(f);
    assert!(!same_time(), "premise: another write time");
    assert!(!daemon_gate::is_deployed(&bin, "1.0.0", &files), "same length, other bytes: not deployed");
    {
        std::fs::copy(&src, &dst).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&dst).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(120)).unwrap();
        drop(f);
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&dst).unwrap();
        assert!(!daemon_gate::is_deployed(&bin, "1.0.0", &files), "control: another write time must be read — unreadable is not deployed");
    }
    assert!(daemon_gate::is_deployed(&bin, "1.0.0", &files), "control: the same bytes, read, are deployed");
    let _ = std::fs::remove_dir_all(&dir);
}
