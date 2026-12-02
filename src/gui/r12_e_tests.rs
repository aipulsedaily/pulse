//! R12-E: one admission decision for every independent starter (GUI,
//! `--install`, a `--daemon` nobody admitted: the Run key), deploys that
//! need the update's exact target and generation, deploys that abort on a
//! failed quiesce, every unended start tracked and failing CLOSED, and the
//! update copy. Every test drives the production path; barriers are
//! channels, process handles, a child's own stdout line and the gate's
//! `on_blocked`, never sleeps.

use std::io::Write as _;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HANDLE;

use crate::gui::daemon_gate::tests::{acquire, fake_daemon, temp_dir, Reap};
use crate::gui::daemon_gate::{self, Ack, UnendedStart, UpdateHeld, UpdatePending, ACK_WAIT};
use crate::gui::ipc::{self, SpawnGate};
use crate::gui::r11_e_tests::{fake_daemon_now, stop_fake, this_test_as_child, this_test_as_detached_child};
use crate::protocol::DaemonInfo;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// The state a handoff leaves once its GUI has exited: a marker holding
/// starts (written here directly: the writer is not under test).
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

fn copies(dir: &Path, bytes: &[u8]) -> Vec<crate::DeployCopy> {
    let src = dir.join(format!("src-{}.exe", uuid::Uuid::new_v4()));
    std::fs::write(&src, bytes).unwrap();
    vec![crate::DeployCopy { src, dst: dir.join("bin").join("pulse.exe") }]
}

fn strays(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| {
            let n = e.as_ref().unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with(daemon_gate::STRAY_PREFIX) && n.ends_with(".json")
        })
        .count()
}

/// A connect that must not start anything: the refusal it returns.
fn refused_connect(dir: &Path) -> anyhow::Error {
    static GATE: SpawnGate = SpawnGate::new();
    let spawned = AtomicUsize::new(0);
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &dir.join("daemon.json"),
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("test: spawned")
        },
        &ipc::judge_record,
        &GATE,
    )
    .err()
    .expect("refused");
    assert_eq!(spawned.load(Ordering::SeqCst), 0, "nothing may start: {err}");
    err
}

/// Read a child's stdout lines until one says `prefix` (from there on: the
/// test harness prints the test's name on the same line first).
fn line_starting(out: &mut impl std::io::BufRead, prefix: &str) -> String {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the child ended before saying '{prefix}'");
        if let Some(at) = line.find(prefix) {
            return line[at..].trim().to_string();
        }
    }
}

// ─────────────── E1: one admission decision for every starter ───────────────

/// Astra 8, the Run key: a `--daemon` nobody admitted (no nonce, or a nonce
/// that is not the current admission) takes the gate and is refused by the
/// SAME decision while an update holds starts (it exits before any lock).
/// Once the update's target is deployed it is admitted UNDER THE GATE and
/// (R13-E) reserves its start: a quiesce arriving while it is paused before
/// its lock is held off.
#[test]
fn a_daemon_nobody_admitted_takes_the_same_decision_under_the_gate() {
    let dir = temp_dir("runkey");
    bin_with(&dir, b"v1", "1.0.0");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    for nonce in [None, Some("a-nonce-nobody-issued")] {
        let mut c = fake_daemon_now(&dir);
        if let Some(n) = nonce {
            c.env(daemon_gate::ADMISSION_ENV, n);
        }
        let mut child = c.spawn().unwrap();
        let reap = Reap::of(child.id());
        assert!(reap.wait_exit(Duration::from_secs(20)), "{nonce:?}: decided at once");
        assert_eq!(child.wait().unwrap().code(), Some(6), "{nonce:?}: the Run-key start was refused by the update's hold");
        assert!(!dir.join("daemon.json").exists() && !dir.join("daemon.lock").exists(), "{nonce:?}: it took nothing");
    }
    assert_eq!(marker(&dir).unwrap().gen, "g1", "the hold is untouched");
    // The update's target is deployed: the next start is admitted under
    // the gate (the inert marker is removed by that decision). R15-E: the
    // update's whole file set, its controller included.
    std::fs::write(dir.join("bin").join("pulse-ctl.exe"), b"c2").unwrap();
    std::fs::write(dir.join("bin").join(".version"), "2.0.0").unwrap();
    let mut child = fake_daemon(&dir).stdout(Stdio::piped()).spawn().unwrap();
    let reap = Reap::of(child.id());
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    assert_eq!(line_starting(&mut out, "admitted"), "admitted UnderGate");
    assert!(marker(&dir).is_none(), "a deployed update's marker is gone");
    // Paused before its lock: R13-E, its reservation (not the gate) keeps
    // a quiesce off.
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let early = daemon_gate::quiesce_with(&dir, Duration::from_millis(300), &move || blocked_tx.send(()).unwrap());
    blocked_rx.try_recv().expect("the quiesce found the start under way");
    assert!(early.is_err(), "no quiesce while a self-admitted start has not published its record");
    drop(early);
    writeln!(child.stdin.take().unwrap(), "go").unwrap();
    // Its record published, the quiesce stops that service.
    let q = daemon_gate::quiesce_with(&dir, Duration::from_secs(20), &|| {});
    assert!(q.is_ok(), "{:?}", q.as_ref().err());
    drop(q);
    let rec: DaemonInfo = serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).unwrap();
    assert_eq!(rec.pid, child.id());
    assert!(reap.wait_exit(Duration::from_secs(10)));
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child its starter admitted is let in by the starter's nonce (it never
/// waits on the gate its starter holds), and only while that ack runs: the
/// same nonce afterwards is not an admission (the record is gone), so a
/// process that inherited it takes the gate like any other start.
#[test]
fn a_starter_admits_its_child_only_while_its_ack_runs() {
    let dir = temp_dir("nonce");
    let held = acquire(&dir, Duration::from_secs(5)).unwrap();
    let mut nonce = None;
    let mut said = None;
    let ack = daemon_gate::spawn_acked_with(
        &held,
        fake_daemon(&dir).stdout(Stdio::piped()),
        ACK_WAIT,
        |child: &mut Child| {
            let rec: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("start-admission.json")).unwrap()).unwrap();
            nonce = Some(rec["nonce"].as_str().unwrap().to_string());
            let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
            said = Some(line_starting(&mut out, "admitted"));
            writeln!(child.stdin.take().unwrap(), "go").unwrap();
        },
        &|c: &mut Child| c.kill(),
    )
    .unwrap();
    assert_eq!(ack, Ack::Ready);
    assert_eq!(said.as_deref(), Some("admitted ByStarter"), "let in by its starter's nonce");
    assert!(!dir.join("start-admission.json").exists(), "the admission ends with the ack");
    drop(held);
    // The same nonce, after the ack: taken through the gate (a live
    // service: the start then loses the instance lock).
    let mut late = fake_daemon_now(&dir).env(daemon_gate::ADMISSION_ENV, nonce.unwrap()).stdout(Stdio::piped()).spawn().unwrap();
    let reap = Reap::of(late.id());
    let mut out = std::io::BufReader::new(late.stdout.take().unwrap());
    assert_eq!(line_starting(&mut out, "admitted"), "admitted UnderGate", "a stale nonce admits nothing by itself");
    assert!(reap.wait_exit(Duration::from_secs(20)), "the loser exits");
    let _ = late.wait();
    // A starter that crashed mid-ack left its record (and released its
    // gate by dying): its nonce admits nothing either.
    let mut dead = idle();
    let dead_pid = dead.id();
    drop(dead.stdin.take());
    let _ = dead.wait();
    drop(dead);
    let rec = daemon_gate::AdmissionRecord { nonce: "left-by-a-crash".into(), starter: dead_pid, starter_created: 1 };
    std::fs::write(dir.join("start-admission.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    let mut orphan = fake_daemon_now(&dir).env(daemon_gate::ADMISSION_ENV, "left-by-a-crash").stdout(Stdio::piped()).spawn().unwrap();
    let reap = Reap::of(orphan.id());
    let mut out = std::io::BufReader::new(orphan.stdout.take().unwrap());
    assert_eq!(line_starting(&mut out, "admitted"), "admitted UnderGate", "a dead starter's admission admits nothing by itself");
    assert!(reap.wait_exit(Duration::from_secs(20)));
    let _ = orphan.wait();
    stop_fake(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `spawn_acked` (every starter's spawn) makes the admission decision
/// itself, under the gate it is given: no child while an update holds
/// starts, nor while an unended start lives.
#[test]
fn the_spawn_itself_is_admitted() {
    let dir = temp_dir("spawn-admit");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    let held = acquire(&dir, Duration::from_secs(5)).unwrap();
    let spawned = AtomicUsize::new(0);
    let err = daemon_gate::spawn_acked_with(&held, &mut fake_daemon_now(&dir), ACK_WAIT, |_: &mut Child| {
        spawned.fetch_add(1, Ordering::SeqCst);
    }, &|c: &mut Child| c.kill())
        .expect_err("refused under the update's hold");
    assert!(err.is::<UpdateHeld>(), "{err}");
    std::fs::remove_file(dir.join(daemon_gate::UPDATE_MARKER)).unwrap();
    let mut stray = idle();
    daemon_gate::record_stray(&dir, &stray).unwrap();
    let err = daemon_gate::spawn_acked_with(&held, &mut fake_daemon_now(&dir), ACK_WAIT, |_: &mut Child| {
        spawned.fetch_add(1, Ordering::SeqCst);
    }, &|c: &mut Child| c.kill())
        .expect_err("refused while an unended start lives");
    assert!(err.is::<UnendedStart>(), "{err}");
    assert_eq!(spawned.load(Ordering::SeqCst), 0, "no child was spawned");
    assert!(!dir.join("start-admission.json").exists(), "no admission was issued");
    drop(stray.stdin.take());
    let _ = stray.wait();
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 8, `--install`: an installer of another version than the update's
/// target (the OLD version included) neither replaces bin\ nor starts a
/// service while the handoff holds; an installer of the exact target
/// deploys, ends the hold, and starts the service (admitted).
#[test]
fn an_install_during_an_update_needs_the_exact_target() {
    let dir = temp_dir("install-hold");
    bin_with(&dir, b"v1", "1.0.0");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    for other in ["1.0.0", "3.0.0"] {
        let err = crate::install_in(&dir, other, &copies(&dir, b"other"), &mut fake_daemon_now(&dir), &|| {})
            .err()
            .unwrap_or_else(|| panic!("v{other}: refused"));
        assert!(err.is::<UpdateHeld>(), "v{other}: {err}");
        assert!(err.to_string().contains("(v1.0.0 to v2.0.0)"), "{err}");
        assert_eq!(bin_bytes(&dir), b"v1", "v{other}: bin\\ untouched");
        assert!(!dir.join("daemon.json").exists(), "v{other}: no service started");
        assert_eq!(marker(&dir).unwrap().gen, "g1", "v{other}: the hold stays");
    }
    // R16-E (Astra 14b): the hold ends only over both executables (the
    // controller is installed already).
    std::fs::write(dir.join("bin").join("pulse-ctl.exe"), b"c").unwrap();
    let ack = crate::install_in(&dir, "2.0.0", &copies(&dir, b"v2"), &mut fake_daemon_now(&dir), &|| {}).unwrap();
    assert_eq!(ack, crate::Installed::Deployed(Ack::Ready));
    assert_eq!(bin_bytes(&dir), b"v2");
    assert!(marker(&dir).is_none(), "the target's deploy ended the hold");
    stop_fake(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 8: a deploy ends only the hold of the update whose exact TARGET it
/// is (R11: `m.from != version`, so a third version cleared it); bin-sync of
/// another version copies nothing while the hold lasts; an aborted handoff
/// removes only ITS generation.
#[test]
fn a_deploy_ends_only_its_own_targets_hold_by_generation() {
    let dir = temp_dir("target");
    bin_with(&dir, b"v1", "1.0.0");
    hold(&dir, "g1", "1.0.0", "2.0.0");
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    g.may_deploy("3.0.0").err().expect("a third version may not deploy during the hold");
    assert_eq!(marker(&dir).unwrap().gen, "g1", "a third version's deploy does not end the hold");
    drop(g);
    let src = dir.join("pulse-v3.exe");
    std::fs::write(&src, b"v3").unwrap();
    let err = crate::bin_sync_in(&dir, &src, "3.0.0").expect_err("no deploy of another version during the hold");
    assert!(err.contains("(v1.0.0 to v2.0.0)"), "{err}");
    assert_eq!(bin_bytes(&dir), b"v1");
    assert_eq!(std::fs::read_to_string(dir.join("bin").join(".version")).unwrap(), "1.0.0");
    let src = dir.join("pulse-v2.exe");
    std::fs::write(&src, b"v2").unwrap();
    // R16-E (Astra 14b): the target's package carries its controller.
    std::fs::write(dir.join("pulse-ctl.exe"), b"c2").unwrap();
    assert_eq!(crate::bin_sync_in(&dir, &src, "2.0.0"), Ok(true));
    assert!(marker(&dir).is_none(), "the target's deploy ends it");
    // An aborted handoff removes its own generation only.
    let h = daemon_gate::hand_off_update_with(&dir, "2.0.0", "4.0.0", Duration::from_secs(5)).unwrap();
    let mine = marker(&dir).unwrap();
    let mut other = mine.clone();
    other.gen = "someone-else".into();
    std::fs::write(dir.join(daemon_gate::UPDATE_MARKER), serde_json::to_vec(&other).unwrap()).unwrap();
    drop(h);
    assert_eq!(marker(&dir).unwrap().gen, "someone-else", "an abort removes only the generation it wrote");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Astra 8: a second handoff while the first still holds is refused (it
/// would replace the first's marker, and its own abort would remove the
/// only hold while the first's updater swaps). The first is a real child
/// process that exits holding its gate.
#[test]
fn a_second_handoff_is_refused_while_the_first_holds() {
    let dir = temp_dir("handoff2");
    let mut a = this_test_as_child("gui::r11_e_tests::update_gui_child")
        .env("PULSE_R11E_UPDATE_DIR", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let reap_a = Reap::of(a.id());
    let mut out = std::io::BufReader::new(a.stdout.take().unwrap());
    line_starting(&mut out, "handed-off");
    writeln!(a.stdin.take().unwrap(), "exit").unwrap();
    assert!(reap_a.wait_exit(Duration::from_secs(20)), "GUI A exited");
    let _ = a.wait();
    let first = marker(&dir).unwrap();
    let err = daemon_gate::hand_off_update_with(&dir, "1.0.0", "2.0.0", Duration::from_secs(5)).err().expect("refused");
    assert!(err.is::<UpdateHeld>() && err.to_string().contains("handed off first"), "{err}");
    assert_eq!(marker(&dir).unwrap(), first, "the first handoff's marker is intact");
    let _ = std::fs::remove_dir_all(&dir);
}

/// "Re-read the sidecar under the gate": bin-sync decided to deploy before
/// it had the gate; another deployer finished while it waited. Under the
/// gate it sees that and copies nothing over it.
#[test]
fn bin_sync_reads_the_deployed_version_again_under_the_gate() {
    let dir = temp_dir("resync");
    bin_with(&dir, b"v1", "1.0.0");
    let src = dir.join("pulse-v2.exe");
    // R14-E: the same build as the other deployer's (the deployed
    // predicate compares the bytes supplied: another build of the same
    // version is repaired).
    std::fs::write(&src, b"v2-theirs").unwrap();
    let g = acquire(&dir, Duration::from_secs(5)).unwrap();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (d, s) = (dir.clone(), src.clone());
    let sync = std::thread::spawn(move || crate::bin_sync_in_with(&d, &s, "2.0.0", &move || blocked_tx.send(()).unwrap()));
    blocked_rx.recv_timeout(Duration::from_secs(20)).expect("bin-sync waits for the gate");
    // Meanwhile (under this gate) another deployer put v2 in place.
    bin_with(&dir, b"v2-theirs", "2.0.0");
    let theirs_at = std::fs::metadata(dir.join("bin").join("pulse.exe")).unwrap().modified().unwrap();
    drop(g);
    assert_eq!(sync.join().unwrap(), Ok(false), "already deployed");
    assert_eq!(bin_bytes(&dir), b"v2-theirs", "nothing copied over the other deploy");
    assert_eq!(std::fs::metadata(dir.join("bin").join("pulse.exe")).unwrap().modified().unwrap(), theirs_at, "not rewritten");
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E2: a failed quiesce replaces nothing ───────────────

/// Astra 9: a service that does not stop (it keeps `daemon.lock`) leaves
/// install, bin-sync and uninstall with nothing replaced, removed or
/// started (R11 warned and went on).
#[test]
fn a_failed_quiesce_replaces_nothing() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("nostop");
    bin_with(&dir, b"v1", "1.0.0");
    let service = std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(dir.join("daemon.lock")).unwrap();
    let err = crate::install_in(&dir, "2.0.0", &copies(&dir, b"v2"), &mut fake_daemon_now(&dir), &|| panic!("install went on past a failed quiesce"))
        .expect_err("install aborts");
    assert!(err.to_string().contains("nothing was replaced"), "{err}");
    assert_eq!(bin_bytes(&dir), b"v1");
    assert!(!dir.join("daemon.json").exists(), "nothing started");
    let src = dir.join("pulse-v2.exe");
    std::fs::write(&src, b"v2").unwrap();
    let err = crate::bin_sync_in(&dir, &src, "2.0.0").expect_err("bin-sync aborts");
    assert!(err.contains("still holds"), "{err}");
    assert_eq!(bin_bytes(&dir), b"v1");
    assert_eq!(std::fs::read_to_string(dir.join("bin").join(".version")).unwrap(), "1.0.0");
    assert!(!crate::uninstall_bin_in(&dir, &|| panic!("uninstall went on past a failed quiesce")), "uninstall aborts");
    assert_eq!(bin_bytes(&dir), b"v1", "bin\\ is intact");
    drop(service);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A child of the stray tests (not a test): runs until its stdin closes.
#[test]
#[ignore = "a child process of the R12-E stray tests"]
fn idle_child() {
    if std::env::var_os("PULSE_R12E_IDLE").is_none() {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(9);
    });
    let mut s = String::new();
    while std::io::stdin().read_line(&mut s).unwrap_or(0) > 0 {}
}

fn idle() -> Child {
    // R14 (integration): DETACHED — no console. A console child is also
    // referenced by the console host, which lets go of an exited client
    // asynchronously; a DENIED process object so held past this test's last
    // handle is still "cannot be inspected", so the denied test's final
    // quiesce failed under load. Without a console, this test's own handle
    // is the last reference.
    this_test_as_detached_child("gui::r12_e_tests::idle_child")
        .env("PULSE_R12E_IDLE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Astra 9: TWO unended starts are both tracked (R11 kept one record, so
/// the second overwrote the first). While either lives nothing starts and
/// install, bin-sync and uninstall replace nothing; the second exiting does
/// not clear the first.
#[test]
fn every_unended_start_is_tracked_until_it_is_gone() {
    let dir = temp_dir("strays");
    bin_with(&dir, b"v1", "1.0.0");
    let (mut first, mut second) = (idle(), idle());
    daemon_gate::record_stray(&dir, &first).unwrap();
    daemon_gate::record_stray(&dir, &second).unwrap();
    assert_eq!(strays(&dir), 2);
    let err = refused_connect(&dir);
    assert!(err.is::<UnendedStart>(), "{err}");
    let notice = ipc::skew_notice(&err).expect("said");
    assert!(notice.contains(&format!("pid {}", first.id())) && notice.contains(&format!("pid {}", second.id())), "{notice}");
    // The second ends; the first still runs.
    drop(second.stdin.take());
    assert!(Reap::of(second.id()).wait_exit(Duration::from_secs(20)));
    let _ = second.wait();
    let err = refused_connect(&dir);
    assert!(err.to_string().contains(&format!("(pid {})", first.id())) && !err.to_string().contains(&format!("(pid {})", second.id())), "{err}");
    assert!(crate::install_in(&dir, "2.0.0", &copies(&dir, b"v2"), &mut fake_daemon_now(&dir), &|| {}).is_err());
    let src = dir.join("pulse-v2.exe");
    std::fs::write(&src, b"v2").unwrap();
    assert!(crate::bin_sync_in(&dir, &src, "2.0.0").is_err());
    assert!(!crate::uninstall_bin_in(&dir, &|| {}));
    assert_eq!(bin_bytes(&dir), b"v1", "bin\\ intact while the first unended start lives");
    assert!(!dir.join("daemon.json").exists(), "nothing started");
    assert_eq!(strays(&dir), 1, "the gone one's record is removed, the live one's kept");
    drop(first.stdin.take());
    assert!(Reap::of(first.id()).wait_exit(Duration::from_secs(20)));
    let _ = first.wait();
    assert!(daemon_gate::quiesce_with(&dir, Duration::from_secs(5), &|| {}).is_ok(), "quiesced once both are gone");
    assert_eq!(strays(&dir), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Deny every access to `child` (an empty DACL): another open by pid fails
/// as it does on an elevated or protected process.
fn deny_all(child: &Child) {
    use windows::Win32::Security::Authorization::{SetSecurityInfo, SE_KERNEL_OBJECT};
    use windows::Win32::Security::{InitializeAcl, ACL, ACL_REVISION, DACL_SECURITY_INFORMATION};
    let mut buf = [0u64; 8];
    let acl = buf.as_mut_ptr().cast::<ACL>();
    // SAFETY: `buf` is 64 aligned bytes, enough for an empty ACL; the child
    // handle is full-access (from its creation) and valid.
    unsafe {
        InitializeAcl(acl, 64, ACL_REVISION).unwrap();
        let rc = SetSecurityInfo(HANDLE(child.as_raw_handle()), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(acl), None);
        assert_eq!(rc.0, 0, "set the empty DACL");
    }
}

/// Does this process's token hold `SeDebugPrivilege` at all (enabled or
/// not)?
fn holds_debug_privilege() -> bool {
    use windows::Win32::Foundation::{CloseHandle, LUID};
    use windows::Win32::Security::{GetTokenInformation, LookupPrivilegeValueW, TokenPrivileges, SE_DEBUG_NAME, TOKEN_PRIVILEGES, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    // SAFETY: own-process token, queried into a buffer sized by the first
    // call; the privilege array is read within its reported count.
    unsafe {
        let mut luid = LUID::default();
        LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut luid).expect("the SeDebugPrivilege LUID");
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).expect("own token");
        let mut len = 0u32;
        let _ = GetTokenInformation(tok, TokenPrivileges, None, 0, &mut len);
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
        let got = GetTokenInformation(tok, TokenPrivileges, Some(buf.as_mut_ptr().cast()), len, &mut len);
        let _ = CloseHandle(tok);
        got.expect("the token's privileges");
        let tp = &*(buf.as_ptr() as *const TOKEN_PRIVILEGES);
        let all = std::slice::from_raw_parts(tp.Privileges.as_ptr(), tp.PrivilegeCount as usize);
        all.iter().any(|p| p.Luid.LowPart == luid.LowPart && p.Luid.HighPart == luid.HighPart)
    }
}

/// Remove `SeDebugPrivilege` from this process's token, for good (only ever
/// FEWER rights: no other test needs it). An elevated runner (GitHub's)
/// holds it, and with it OpenProcess ignores the DACL `deny_all` sets — so
/// the premise "this process cannot be opened" needs it gone. A process
/// that never held it (a normal user's) is unchanged.
fn drop_debug_privilege() {
    use windows::Win32::Foundation::{CloseHandle, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_DEBUG_NAME, SE_PRIVILEGE_REMOVED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    if !holds_debug_privilege() {
        return;
    }
    // SAFETY: own-process token, one privilege entry, no previous state asked.
    unsafe {
        let mut luid = LUID::default();
        LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut luid).expect("the SeDebugPrivilege LUID");
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok).expect("own token");
        let tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_REMOVED }] };
        let r = AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None);
        let _ = CloseHandle(tok);
        r.expect("remove SeDebugPrivilege");
    }
}

/// Neon 1 F4: an unended start Pulse cannot open (denied, as an elevated or
/// protected process is) is NOT taken for gone: quiesce fails and nothing
/// starts (R11 deleted the record and called the service stopped). Once it
/// has really exited, its record goes.
///
/// R16 CI: on an elevated runner this process holds `SeDebugPrivilege`,
/// which opens a process whatever its DACL says — the premise is built by
/// removing it from this test process first (asserted gone). The product is
/// right either way: an elevated Pulse that CAN inspect the start does.
#[test]
fn an_unended_start_that_cannot_be_inspected_fails_closed() {
    drop_debug_privilege();
    assert!(!holds_debug_privilege(), "premise: this process holds no SeDebugPrivilege (the DACL binds it)");
    let dir = temp_dir("denied");
    let mut child = idle();
    daemon_gate::record_stray(&dir, &child).unwrap();
    deny_all(&child);
    let rec = daemon_gate::StrayStart { pid: child.id(), created: 1 };
    assert!(
        matches!(daemon_gate::stray_state(&rec), daemon_gate::StrayState::Unverifiable(_)),
        "premise: the process cannot be opened by its pid"
    );
    let err = daemon_gate::quiesce_with(&dir, Duration::from_secs(5), &|| {}).err().expect("not stopped while it may run");
    assert!(err.to_string().contains("cannot be inspected"), "{err}");
    assert!(refused_connect(&dir).is::<UnendedStart>());
    assert_eq!(strays(&dir), 1, "the record is kept");
    // Its own (full-access) handle still ends it.
    child.kill().unwrap();
    let _ = child.wait();
    // (While any handle keeps the exited, still-denied process object, it
    // is still unverifiable: closed. The last handle is this one.)
    drop(child);
    assert!(daemon_gate::quiesce_with(&dir, Duration::from_secs(5), &|| {}).is_ok(), "gone: quiesced");
    assert_eq!(strays(&dir), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

// ─────────────── E5: the update copy ───────────────

/// Opus A: while an update's handoff holds starts, a connect is refused
/// with the TYPED update refusal, which the GUI says through `skew_notice`
/// ("an update is being applied (vA to vB)…") in place of the generic
/// "Daemon unreachable" banner (`skew_refused`).
#[test]
fn an_update_hold_is_said_as_an_update_not_as_unreachable() {
    let dir = temp_dir("copy");
    hold(&dir, "g1", "0.1.22", "0.1.23");
    let err = refused_connect(&dir);
    assert!(err.is::<UpdateHeld>(), "{err}");
    let notice = ipc::skew_notice(&err).expect("the GUI says it (and hides the unreachable banner)");
    assert_eq!(notice, "an update is being applied (v0.1.22 to v0.1.23) — the service starts once it is deployed");
    assert!(crate::gui::disconnected_banner_hidden(false, ipc::skew_notice(&err).is_some(), false));
    assert!(!crate::gui::disconnected_banner_hidden(false, ipc::skew_notice(&anyhow::anyhow!("connection refused")).is_some(), false));
    let _ = std::fs::remove_dir_all(&dir);
}
