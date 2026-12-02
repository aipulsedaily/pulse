//! R13-E: a durable reservation for every admitted start (a starter that
//! dies after admitting no longer leaves the gate open), a slow but healthy
//! self-started service is never ended (other callers bound their own wait),
//! deploys that decide before they stop anything and commit `bin\.version`
//! last, a deploy permission that carries the handoff generation, an update
//! record that cannot be read failing CLOSED, and an atomic `daemon.json`.
//! Barriers are channels, process handles, named events, a child's own
//! stdout line and the gate's `on_blocked`; never sleeps.

use std::io::{BufRead, Write as _};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::gui::daemon_gate::tests::{acquire, fake_daemon, temp_dir, GoEvent, Reap, GO_EVENT_ENV, PAUSE_ADMIT_ENV};
use crate::gui::daemon_gate::{self, Ack, StartUnderWay, UpdateHeld, UpdatePending, ACK_WAIT};
use crate::gui::ipc::{self, SpawnGate};
use crate::gui::r11_e_tests::{fake_daemon_now, stop_fake, this_test_as_child};
use crate::protocol::DaemonInfo;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn hold(dir: &Path, gen: &str, from: &str, to: &str) {
    let m = UpdatePending { gen: gen.into(), from: from.into(), to: to.into(), pid: 1, until: now() + 100 };
    std::fs::write(dir.join(daemon_gate::UPDATE_MARKER), serde_json::to_vec(&m).unwrap()).unwrap();
}

fn marker(dir: &Path) -> Option<UpdatePending> {
    std::fs::read(dir.join(daemon_gate::UPDATE_MARKER)).ok().map(|b| serde_json::from_slice(&b).unwrap())
}

fn bin_with(dir: &Path, bytes: &[u8], version: &str) {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin").join("pulse.exe"), bytes).unwrap();
    std::fs::write(dir.join("bin").join(".version"), version).unwrap();
}

fn bin_bytes(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("bin").join("pulse.exe")).unwrap()
}

fn sidecar(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join("bin").join(".version")).ok()
}

fn src_file(dir: &Path, bytes: &[u8]) -> std::path::PathBuf {
    let src = dir.join(format!("src-{}.exe", uuid::Uuid::new_v4()));
    std::fs::write(&src, bytes).unwrap();
    src
}

fn reservations(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            let n = e.as_ref().unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with(daemon_gate::RESERVE_PREFIX) && n.ends_with(".json")
        })
        .count()
}

/// Read lines until one contains `prefix`; the text from there on.
fn line_starting(out: &mut impl BufRead, prefix: &str) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the child ended before saying '{prefix}'");
        if let Some(at) = line.find(prefix) {
            return line[at..].trim().to_string();
        }
    }
}

/// A connect: Err, and how many starts it attempted.
fn connect(dir: &Path) -> (anyhow::Result<()>, usize) {
    static GATE: SpawnGate = SpawnGate::new();
    let spawned = AtomicUsize::new(0);
    let r = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &dir.join("daemon.json"),
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("test: spawned")
        },
        &ipc::judge_record,
        &GATE,
    )
    .map(drop);
    (r, spawned.load(Ordering::SeqCst))
}

/// The service a running fake publishes is still the one serving: it was
/// never asked to stop, and its process runs.
fn still_serving(dir: &Path, pid: u32) {
    assert!(!dir.join("shutdown-received").exists(), "the running, already-correct service was asked to stop");
    assert!(!Reap::of(pid).exited(), "the running service is alive");
}

/// Start a fake service under `dir` through the production starter (its
/// ack: Ready, so its record is published when this returns).
fn started(dir: &Path) -> u32 {
    let held = acquire(dir, Duration::from_secs(10)).unwrap();
    let ack = daemon_gate::spawn_acked(&held, &mut fake_daemon_now(dir), ACK_WAIT).unwrap();
    assert_eq!(ack, Ack::Ready);
    drop(held);
    let info: DaemonInfo = serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).unwrap();
    info.pid
}

// ─────────────── E1: a durable reservation for every admitted start ───────────────

/// A child of the starter-death test (not a test): a STARTER process that
/// takes the gate and runs the production `spawn_acked_with` on a fake
/// service paused on the test's named event (it outlives this starter). It
/// says the child's pid; the child itself says how it was admitted on the
/// same (inherited) stdout. The test kills this process mid-ack.
#[test]
#[ignore = "a child process of the R13-E starter-death test"]
fn starter_child() {
    let Some(dir) = std::env::var_os("PULSE_R13E_STARTER_DIR").map(std::path::PathBuf::from) else {
        return;
    };
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(90));
        std::process::exit(9);
    });
    let ev = std::env::var(GO_EVENT_ENV).unwrap();
    let held = acquire(&dir, Duration::from_secs(10)).unwrap();
    let mut cmd = fake_daemon(&dir);
    cmd.env(GO_EVENT_ENV, ev).stdin(Stdio::null()).stdout(Stdio::inherit());
    if let Ok(p) = std::env::var(PAUSE_ADMIT_ENV) {
        cmd.env(PAUSE_ADMIT_ENV, p);
    }
    let _ = daemon_gate::spawn_acked_with(
        &held,
        &mut cmd,
        Duration::from_secs(80),
        |child: &mut Child| {
            println!("spawned {}", child.id());
            std::io::stdout().flush().unwrap();
        },
        &|c: &mut Child| c.kill(),
    );
}

/// Astra 13: the starter dies AFTER its child was admitted `ByStarter` and
/// BEFORE the child takes the instance lock. The gate is free (the starter's
/// handle closed), but the child's durable reservation keeps every other
/// caller off: a quiesce does not call the service stopped, a connect starts
/// nothing, a Run-key start is refused. Once the child publishes, the
/// quiesce that was waiting for it stops THAT service.
#[test]
fn a_starter_that_dies_after_admitting_leaves_its_child_reserved() {
    let dir = temp_dir("r13-starter-death");
    let go = GoEvent::new();
    let mut starter = this_test_as_child("gui::r13_e_tests::starter_child")
        .env("PULSE_R13E_STARTER_DIR", &dir)
        .env(GO_EVENT_ENV, &go.name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let reap_starter = Reap::of(starter.id());
    let mut out = std::io::BufReader::new(starter.stdout.take().unwrap());
    // Both lines, in whichever order the two processes wrote them.
    let (mut child_pid, mut how) = (None, None);
    let mut line = String::new();
    while child_pid.is_none() || how.is_none() {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the starter and its child said what happened");
        if let Some(at) = line.find("spawned ") {
            child_pid = line[at + 8..].trim().parse::<u32>().ok();
        }
        if let Some(at) = line.find("admitted") {
            how = Some(line[at..].trim().to_string());
        }
    }
    let child_pid = child_pid.unwrap();
    let reap_child = Reap::of(child_pid);
    assert_eq!(how.as_deref(), Some("admitted ByStarter"), "premise: admitted by its starter");
    assert_eq!(reservations(&dir), 1, "the admitted start reserved itself before it proceeded");
    // The starter dies mid-ack: its gate goes with it.
    drop(reap_starter);
    let _ = starter.wait();
    drop(acquire(&dir, Duration::from_secs(5)).expect("premise: the dead starter's gate is free"));
    assert!(!reap_child.exited(), "premise: the admitted child lives, paused before its lock");
    // Every other caller is kept off, within ITS bound.
    let t0 = Instant::now();
    let err = daemon_gate::quiesce_with(&dir, Duration::from_millis(400), &|| {}).err().expect("no quiesce while an admitted start can still take the lock");
    assert!(err.is::<StartUnderWay>(), "{err}");
    assert!(err.to_string().contains(&format!("pid {child_pid}")), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(5), "bounded by the caller: {:?}", t0.elapsed());
    let (r, spawned) = connect(&dir);
    assert!(r.is_err() && spawned == 0, "a connect starts nothing behind it ({r:?}, {spawned} spawned)");
    let mut runkey = fake_daemon_now(&dir).spawn().unwrap();
    let reap_runkey = Reap::of(runkey.id());
    assert!(reap_runkey.wait_exit(Duration::from_secs(30)));
    assert_eq!(runkey.wait().unwrap().code(), Some(6), "a Run-key start is refused while it is under way");
    assert!(!dir.join("daemon.json").exists(), "nothing published");
    // A quiesce that waits for it (barrier: it says it is blocked), then
    // the child goes on: lock, record.
    let (seen_tx, seen_rx) = mpsc::channel();
    let quiescer = {
        let dir = dir.clone();
        let blocked = seen_tx.clone();
        std::thread::spawn(move || {
            let res = daemon_gate::quiesce_with(&dir, Duration::from_secs(60), &move || {
                let _ = blocked.send(None);
            });
            let _ = seen_tx.send(Some((res.as_ref().map(drop).map_err(|e| format!("{e:#}")), dir.join("shutdown-received").exists())));
        })
    };
    assert_eq!(seen_rx.recv_timeout(Duration::from_secs(30)).unwrap(), None, "the quiesce waits for the start under way");
    go.go();
    let Some((res, shut_down)) = seen_rx.recv_timeout(Duration::from_secs(60)).unwrap() else { panic!("blocked twice") };
    assert_eq!(res, Ok(()), "quiesced once the start had published");
    assert!(shut_down, "the service the orphaned start became was the one stopped");
    assert!(reap_child.wait_exit(Duration::from_secs(20)));
    assert_eq!(reservations(&dir), 0, "a published start's reservation is settled");
    quiescer.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 13, the other order: the starter dies AFTER its child's first
/// admission check and BEFORE its reservation is on disk. The child's
/// second check (after the reservation) finds no live starter, so it is NOT
/// let in by it: it takes the gate and the same decision (a reservation
/// written once the starter was gone proves nothing about who held the
/// gate meanwhile).
#[test]
fn a_starter_that_dies_before_its_child_reserved_admits_nothing_by_itself() {
    let dir = temp_dir("r13-starter-death-early");
    let (go, pause) = (GoEvent::new(), GoEvent::new());
    let mut starter = this_test_as_child("gui::r13_e_tests::starter_child")
        .env("PULSE_R13E_STARTER_DIR", &dir)
        .env(GO_EVENT_ENV, &go.name)
        .env(PAUSE_ADMIT_ENV, &pause.name)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let reap_starter = Reap::of(starter.id());
    let mut out = std::io::BufReader::new(starter.stdout.take().unwrap());
    let (mut child_pid, mut paused) = (None, false);
    let mut line = String::new();
    while child_pid.is_none() || !paused {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the starter and its child said what happened");
        if let Some(at) = line.find("spawned ") {
            child_pid = line[at + 8..].trim().parse::<u32>().ok();
        }
        assert!(!line.contains("admitted"), "premise: paused before any admission: {line}");
        paused |= line.contains("paused-admit");
    }
    let reap_child = Reap::of(child_pid.unwrap());
    drop(reap_starter);
    let _ = starter.wait();
    pause.go();
    assert_eq!(line_starting(&mut out, "admitted"), "admitted UnderGate", "not let in by a starter that died before its reservation");
    assert_eq!(reservations(&dir), 1, "reserved under the gate instead (its first one withdrawn)");
    go.go();
    let q = daemon_gate::quiesce_with(&dir, Duration::from_secs(60), &|| {});
    assert!(q.is_ok(), "{:?}", q.as_ref().err());
    drop(q);
    assert!(reap_child.wait_exit(Duration::from_secs(20)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 13: a reservation that cannot be written admits nothing, by its
/// starter's nonce or under the gate (in-process: this test is the starter).
#[test]
fn a_reservation_that_cannot_be_written_admits_nothing() {
    let dir = temp_dir("r13-noreserve");
    let path = daemon_gate::reservation_path(&dir, std::process::id(), daemon_gate::self_created().unwrap());
    crate::daemon::privfile::test_fail_writes(&path, true);
    let err = daemon_gate::admit_daemon(&dir, None, Duration::from_secs(5)).expect_err("under the gate: not admitted");
    assert!(format!("{err:#}").contains("not admitted"), "{err:#}");
    let rec = daemon_gate::AdmissionRecord { nonce: "n1".into(), starter: std::process::id(), starter_created: daemon_gate::self_created().unwrap() };
    std::fs::write(dir.join("start-admission.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    let err = daemon_gate::admit_daemon(&dir, Some("n1"), Duration::from_secs(5)).expect_err("by its starter: not admitted");
    assert!(format!("{err:#}").contains("not admitted"), "{err:#}");
    crate::daemon::privfile::test_fail_writes(&path, false);
    assert_eq!(reservations(&dir), 0);
    drop(acquire(&dir, Duration::from_millis(1)).expect("the gate was released"));
    // Writable: admitted (by the starter's nonce), reserved.
    assert_eq!(daemon_gate::admit_daemon(&dir, Some("n1"), Duration::from_secs(5)).unwrap(), daemon_gate::DaemonAdmission::ByStarter);
    assert_eq!(reservations(&dir), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 13: an unended start whose record cannot be written is a FAILURE
/// of the start (R12 logged it and said "recorded").
#[test]
fn an_unended_start_that_cannot_be_recorded_is_a_failure() {
    let dir = temp_dir("r13-norecord");
    let held = acquire(&dir, Duration::from_secs(5)).unwrap();
    let mut reap = None;
    let mut paused = None;
    let mut record = None;
    let res = daemon_gate::spawn_acked_with(
        &held,
        &mut fake_daemon(&dir),
        Duration::from_millis(300),
        |child: &mut Child| {
            reap = Some(Reap::of(child.id()));
            paused = child.stdin.take();
            let p = daemon_gate::stray_path(&dir, child);
            crate::daemon::privfile::test_fail_writes(&p, true);
            record = Some(p);
        },
        &|_: &mut Child| Err(std::io::Error::other("test: it cannot be ended")),
    );
    crate::daemon::privfile::test_fail_writes(record.as_ref().unwrap(), false);
    let err = res.expect_err("an unrecorded unended start is an error, not Ack::Unended");
    assert!(err.to_string().contains("could not be recorded"), "{err}");
    assert!(!record.unwrap().exists());
    drop(paused);
    drop(reap);
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E2: a slow healthy self-starter is never ended ───────────────

/// Astra / Neon 1 F6: a `--daemon` nobody admitted (the Run key) that is
/// slow to publish (paused before its lock past `ACK_WAIT`) is NOT ended:
/// it owns its startup through its reservation, the gate is free for
/// others at once, and OTHER callers bound their own wait. Released, it
/// publishes, and a quiesce then stops it.
#[test]
fn a_slow_healthy_self_started_service_is_never_ended() {
    let dir = temp_dir("r13-slow");
    let go = GoEvent::new();
    let mut child = fake_daemon(&dir).env(GO_EVENT_ENV, &go.name).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
    let reap = Reap::of(child.id());
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    assert_eq!(line_starting(&mut out, "admitted"), "admitted UnderGate");
    drop(acquire(&dir, Duration::from_millis(1)).expect("the gate is handed over: free at once"));
    let t0 = Instant::now();
    let err = daemon_gate::quiesce_with(&dir, Duration::from_millis(300), &|| {}).err().expect("not quiesced under way");
    assert!(err.is::<StartUnderWay>(), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(5), "the other caller's wait is its own bound: {:?}", t0.elapsed());
    // A healthy start that crosses the old 10 s bound is still alive.
    assert!(!reap.wait_exit(ACK_WAIT + Duration::from_secs(3)), "a slow, healthy self-started service ended itself");
    go.go();
    let q = daemon_gate::quiesce_with(&dir, Duration::from_secs(60), &|| {});
    assert!(q.is_ok(), "quiesced once it published: {:?}", q.as_ref().err());
    drop(q);
    let rec: DaemonInfo = serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(rec.pid, child.id(), "it published its own record");
    assert!(dir.join("shutdown-received").exists());
    assert!(reap.wait_exit(Duration::from_secs(20)));
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Neon 1 F6: `daemon.json` is replaced atomically: a reader that opened
/// the old record keeps reading the old record, whole (R12 truncated and
/// rewrote it in place). The daemon publishes through this function.
#[test]
fn a_service_record_is_published_atomically() {
    use std::io::{Read, Seek};
    let dir = temp_dir("r13-publish");
    let path = dir.join("daemon.json");
    let old = br#"{"port":1,"token":"old","pid":1,"proto":1}"#;
    std::fs::write(&path, old).unwrap();
    let mut reader = std::fs::File::open(&path).unwrap();
    daemon_gate::publish_record(&path, br#"{"port":2,"token":"new-and-longer","pid":2,"proto":1}"#).unwrap();
    let mut seen = Vec::new();
    reader.seek(std::io::SeekFrom::Start(0)).unwrap();
    reader.read_to_end(&mut seen).unwrap();
    assert_eq!(seen, old, "the open reader saw the old record whole");
    assert!(std::fs::read_to_string(&path).unwrap().contains("new-and-longer"));
    drop(reader);
    let src = include_str!("../daemon/mod.rs");
    assert!(
        src.contains("daemon_gate::publish_record(&daemon_info_path()") && !src.contains("std::fs::write(daemon_info_path()"),
        "the daemon publishes daemon.json through publish_record"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E3: deploys decide first, commit last ───────────────

/// Astra 14: `--install` records the version it deployed (R12 left a
/// previous bin-sync's `.version`, so v1 bytes were claimed as v2), and a
/// deploy that fails after replacing an executable leaves no claim of the
/// OLD version over the new bytes.
#[test]
fn an_install_commits_its_version_last() {
    let dir = temp_dir("r13-install-version");
    bin_with(&dir, b"v2", "2.0.0");
    let copies = vec![crate::DeployCopy { src: src_file(&dir, b"v1"), dst: dir.join("bin").join("pulse.exe"), required: true }];
    let ack = crate::install_in(&dir, "1.0.0", &copies, &mut fake_daemon_now(&dir), &|| {}).unwrap();
    assert_eq!(ack, Ack::Ready);
    assert_eq!(bin_bytes(&dir), b"v1");
    assert_eq!(sidecar(&dir).as_deref(), Some("1.0.0"), "the install records what it deployed");
    stop_fake(&dir);
    // Half-way: pulse.exe is replaced, then a required copy fails.
    bin_with(&dir, b"v2", "2.0.0");
    let copies = vec![
        crate::DeployCopy { src: src_file(&dir, b"v1"), dst: dir.join("bin").join("pulse.exe"), required: true },
        crate::DeployCopy { src: dir.join("no-such-source.exe"), dst: dir.join("bin").join("pulse-ctl.exe"), required: true },
    ];
    let shut = dir.join("shutdown-received");
    let _ = std::fs::remove_file(&shut);
    assert!(crate::install_in(&dir, "1.0.0", &copies, &mut fake_daemon_now(&dir), &|| {}).is_err());
    assert_eq!(bin_bytes(&dir), b"v1", "premise: an executable was replaced");
    assert_ne!(sidecar(&dir).as_deref(), Some("2.0.0"), "the old version's claim was withdrawn before the replace");
    assert_eq!(sidecar(&dir), None, "and no version is claimed for a failed deploy");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Neon 2 N12-7 / Astra 14: bin-sync decides under the gate BEFORE it
/// stops anything: another deployer finished (and started its correct
/// service) while this one waited for the gate, so it copies nothing and
/// stops nothing. And a sidecar that names the version over a missing
/// executable is not "deployed".
#[test]
fn bin_sync_stops_nothing_that_is_already_deployed() {
    let dir = temp_dir("r13-binsync-first");
    bin_with(&dir, b"v1", "1.0.0");
    let src = src_file(&dir, b"v2-mine");
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (d, s) = (dir.clone(), src.clone());
    let sync = std::thread::spawn(move || {
        crate::bin_sync_in_with(&d, &s, "2.0.0", &move || {
            let _ = blocked_tx.send(());
        })
    });
    blocked_rx.recv_timeout(Duration::from_secs(20)).expect("bin-sync waits for the gate");
    // Meanwhile, under this gate, another deployer put v2 in place AND
    // started its service.
    bin_with(&dir, b"v2-theirs", "2.0.0");
    let ack = daemon_gate::spawn_acked(&g, &mut fake_daemon_now(&dir), ACK_WAIT).unwrap();
    assert_eq!(ack, Ack::Ready);
    let pid: DaemonInfo = serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).unwrap();
    drop(g);
    assert_eq!(sync.join().unwrap(), Ok(false), "already deployed");
    assert_eq!(bin_bytes(&dir), b"v2-theirs", "nothing copied over the other deploy");
    still_serving(&dir, pid.pid);
    stop_fake(&dir);
    // The sidecar names v3, its executable is gone: deployed now.
    std::fs::remove_file(dir.join("bin").join("pulse.exe")).unwrap();
    std::fs::write(dir.join("bin").join(".version"), "3.0.0").unwrap();
    let src = src_file(&dir, b"v3");
    assert_eq!(crate::bin_sync_in(&dir, &src, "3.0.0"), Ok(true), "a version claim over no executable is not deployed");
    assert_eq!(bin_bytes(&dir), b"v3");
    assert_eq!(sidecar(&dir).as_deref(), Some("3.0.0"));
    // Half-way: pulse.exe replaced, then its required controller copy
    // fails (the source is a directory): no claim survives over v4 bytes.
    let pkg = dir.join("pkg");
    std::fs::create_dir_all(pkg.join("pulse-ctl.exe")).unwrap();
    std::fs::write(pkg.join("pulse.exe"), b"v4").unwrap();
    assert!(crate::bin_sync_in(&dir, &pkg.join("pulse.exe"), "4.0.0").is_err());
    assert_eq!(bin_bytes(&dir), b"v4", "premise: an executable was replaced");
    assert_eq!(sidecar(&dir), None, "v3's claim was withdrawn before the replace, and no claim was committed");
    let _ = std::fs::remove_dir_all(&dir);
}

/// N12-7: an install refused by an update to another version stops nothing
/// (R12 quiesced first, then refused).
#[test]
fn a_refused_install_stops_nothing() {
    let dir = temp_dir("r13-install-first");
    bin_with(&dir, b"v1", "1.0.0");
    let pid = started(&dir);
    hold(&dir, "g1", "1.0.0", "2.0.0");
    let copies = vec![crate::DeployCopy { src: src_file(&dir, b"v3"), dst: dir.join("bin").join("pulse.exe"), required: true }];
    let err = crate::install_in(&dir, "3.0.0", &copies, &mut fake_daemon_now(&dir), &|| panic!("copied past a refusal")).expect_err("refused");
    assert!(err.is::<UpdateHeld>(), "{err}");
    still_serving(&dir, pid);
    assert_eq!(bin_bytes(&dir), b"v1");
    // A second handoff is refused before anything is stopped, too.
    assert!(daemon_gate::hand_off_update_with(&dir, "1.0.0", "4.0.0", Duration::from_secs(5)).is_err());
    still_serving(&dir, pid);
    stop_fake(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 14: the deploy permission carries the handoff generation it saw;
/// its `deployed` ends only THAT generation (a marker written after the
/// check, by any writer, is never ended by this deploy), and a permission
/// given while no update held ends nothing.
#[test]
fn a_deploy_ends_only_the_generation_it_was_permitted_under() {
    let dir = temp_dir("r13-gen");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let d = g.may_deploy("2.0.0").unwrap();
    hold(&dir, "g2", "1.0.0", "2.0.0");
    d.deployed();
    assert_eq!(marker(&dir).unwrap().gen, "g2", "another generation's hold is not ended");
    std::fs::remove_file(dir.join(daemon_gate::UPDATE_MARKER)).unwrap();
    let d = g.may_deploy("2.0.0").unwrap();
    hold(&dir, "g3", "1.0.0", "2.0.0");
    d.deployed();
    assert_eq!(marker(&dir).unwrap().gen, "g3", "a permission given with no hold ends none");
    let d = g.may_deploy("2.0.0").unwrap();
    d.deployed();
    assert!(marker(&dir).is_none(), "its own generation is ended");
    drop(g);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 14: an update record that exists and cannot be READ is
/// unverifiable, not absent (R12: `read(..).ok()?`): starts, deploys and
/// handoffs are refused while it cannot be read, and it is kept.
#[test]
fn an_unreadable_update_record_holds() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("r13-unreadable");
    bin_with(&dir, b"v1", "1.0.0");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(dir.join(daemon_gate::UPDATE_MARKER)).unwrap();
    assert!(std::fs::read(dir.join(daemon_gate::UPDATE_MARKER)).is_err(), "premise: it cannot be read");
    let (r, spawned) = connect(&dir);
    let err = r.expect_err("refused");
    assert_eq!(spawned, 0, "nothing started: {err}");
    assert!(err.is::<UpdateHeld>() && err.to_string().contains("cannot be read"), "{err}");
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    assert!(g.may_deploy("1.0.0").is_err() && g.may_deploy("2.0.0").is_err(), "no deploy over an unverifiable hold");
    drop(g);
    let src = src_file(&dir, b"v2");
    assert!(crate::bin_sync_in(&dir, &src, "2.0.0").is_err());
    assert_eq!(bin_bytes(&dir), b"v1");
    assert!(daemon_gate::hand_off_update_with(&dir, "1.0.0", "3.0.0", Duration::from_secs(5)).is_err());
    drop(lock);
    assert_eq!(marker(&dir).unwrap().gen, "g1", "kept");
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E4: the discard toast ───────────────

/// Opus A: the GUI raises a transient toast when a terminal's status note
/// says MORE keystrokes were discarded (the notes below are the daemon's
/// `nesthook::undelivered_note` / `with_undelivered` output, verbatim; that
/// module is the daemon's own): growth only, a first
/// count is growth, a note that persists or is rewritten around the same
/// count is not news.
#[test]
fn a_discard_is_toasted_once_per_growth() {
    use crate::gui::{newly_undelivered, undelivered_in};
    use std::collections::HashMap;
    assert_eq!(undelivered_in("1 keystroke typed during setup was not delivered — Pulse could not confirm the shell it was typed for"), Some(1));
    assert_eq!(
        undelivered_in("not persistent: the host refused · 7 keystrokes typed during setup were not delivered — Pulse could not confirm the shell they were typed for"),
        Some(7)
    );
    assert_eq!(undelivered_in("not persistent: the host refused"), None);
    let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let seen: HashMap<_, _> = [(a, 3)].into();
    let now: HashMap<_, _> = [(a, 3), (b, 2)].into();
    assert_eq!(newly_undelivered(&seen, &now), vec![(b, 2)], "a first count is news; an unchanged one is not");
    let now2: HashMap<_, _> = [(a, 5), (b, 2)].into();
    assert_eq!(newly_undelivered(&now, &now2), vec![(a, 2)], "growth by how much");
    // A new episode drops the segment, then a SMALLER count comes back: the
    // absence resets what was seen (the GUI keeps only the latest counts).
    let gone: HashMap<_, _> = [(b, 2)].into();
    assert_eq!(newly_undelivered(&now2, &gone), vec![], "the segment went: nothing to say");
    let back: HashMap<_, _> = [(a, 1), (b, 2)].into();
    assert_eq!(newly_undelivered(&gone, &back), vec![(a, 1)], "the next episode's discard is said");
    let mut grown = newly_undelivered(&HashMap::new(), &now2);
    grown.sort();
    let mut want = vec![(a, 5), (b, 2)];
    want.sort();
    assert_eq!(grown, want);
}
