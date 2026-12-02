//! R11-E: the update handoff across processes, the gate's bounds, install
//! and uninstall under the gate, the restore off the paint thread, and port
//! ownership by the accepted connection. Every test drives the production
//! path; barriers are channels, process handles and the gate's own
//! `on_blocked`, never sleeps.

use std::io::{BufRead as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::gui::daemon_gate::tests::{acquire, fake_daemon, temp_dir, Reap};
use crate::gui::daemon_gate::{self, Ack, ACK_WAIT};
use crate::gui::ipc::{self, Judge, Judged, RecordedPid, SpawnGate};
use crate::gui::portowner::{self, PortOwner};
use crate::protocol::DaemonInfo;

/// The fake service, released at once (no stdin pause).
pub(crate) fn fake_daemon_now(dir: &Path) -> Command {
    let mut c = fake_daemon(dir);
    c.env("PULSE_R10E_FAKE_NOPAUSE", "1").stdin(Stdio::null());
    c
}

/// Stop a fake service of `dir` (by its own Shutdown) and reap it by the
/// pid its record names (opened while alive: never another process).
pub(crate) fn stop_fake(dir: &Path) {
    let info: Option<DaemonInfo> = std::fs::read(dir.join("daemon.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(info) = info {
        let reap = Reap::of(info.pid);
        let _ = ipc::request_shutdown_within(&dir.join("daemon.json"), Duration::from_secs(4));
        assert!(reap.wait_exit(Duration::from_secs(10)), "the fake service exited");
    }
}

pub(crate) fn this_test_as_child(name: &str) -> Command {
    as_child(crate::hidden_command(std::env::current_exe().unwrap()), name)
}

/// R16-E: `this_test_as_child` with NO console (`crate::detached_command`).
pub(crate) fn this_test_as_detached_child(name: &str) -> Command {
    as_child(crate::detached_command(std::env::current_exe().unwrap()), name)
}

fn as_child(mut c: Command, name: &str) -> Command {
    c.args([name, "--exact", "--ignored", "--nocapture", "--test-threads=1"]);
    c
}

// ───────────────────────── E1: the update handoff ─────────────────────────

/// A child of the handoff test (not a test): "GUI A". It runs the
/// production update handoff (`hand_off_update_with`: quiesce under the
/// gate, then the update-in-progress marker under it), says so, and exits
/// HOLDING the gate when told (the handoff's `process::exit`).
#[test]
#[ignore = "a child process of the update handoff test"]
fn update_gui_child() {
    let Some(dir) = std::env::var_os("PULSE_R11E_UPDATE_DIR").map(PathBuf::from) else {
        return;
    };
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(9);
    });
    let handoff = daemon_gate::hand_off_update_with(&dir, "1.0.0", "2.0.0", Duration::from_secs(10)).expect("handed off");
    println!("handed-off");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    handoff.exit(0);
}

/// THE UPDATE HANDOFF (Astra 12): GUI A (a child PROCESS) hands off an
/// update and EXITS, which releases its gate; the updater has not deployed
/// yet. GUI B (this process, whose own spawn block was never raised) takes
/// the gate and must start NOTHING: the persisted marker A wrote under the
/// gate holds starts. Only the new GUI's production bin-sync deploy
/// (`bin_sync_in`, under the gate) ends the hold, and then B starts the
/// service.
#[test]
fn an_update_holds_starts_in_every_process_until_its_replacement_is_deployed() {
    let dir = temp_dir("handoff");
    let info_path = dir.join("daemon.json");
    let mut a = this_test_as_child("gui::r11_e_tests::update_gui_child")
        .env("PULSE_R11E_UPDATE_DIR", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let reap_a = Reap::of(a.id());
    let mut out = std::io::BufReader::new(a.stdout.take().unwrap());
    let mut said = String::new();
    while !said.contains("handed-off") {
        said.clear();
        assert!(out.read_line(&mut said).unwrap() > 0, "GUI A ended before handing off");
    }
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists(), "the marker is written under A's gate");
    // GUI A exits for the updater (its gate goes with it). Paused here:
    // after A's exit, before any deployment.
    writeln!(a.stdin.take().unwrap(), "exit").unwrap();
    assert!(reap_a.wait_exit(Duration::from_secs(20)), "GUI A exited");
    let _ = a.wait();
    static GATE: SpawnGate = SpawnGate::new();
    let spawned = AtomicUsize::new(0);
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &info_path,
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("test: spawned")
        },
        &ipc::judge_record,
        &GATE,
    )
    .err()
    .expect("no start while the handed-off update is not deployed");
    assert_eq!(spawned.load(Ordering::SeqCst), 0, "GUI B started the old service behind the update: {err}");
    assert!(err.to_string().contains("an update is being applied (v1.0.0 to v2.0.0)"), "{err}");
    // The new GUI's bin-sync deploys v2.0.0 (production path, under the gate).
    let src = dir.join("pulse-v2.exe");
    std::fs::write(&src, b"v2").unwrap();
    // R16-E (Astra 14b): the package carries its controller.
    std::fs::write(dir.join("pulse-ctl.exe"), b"c2").unwrap();
    assert_eq!(crate::bin_sync_in(&dir, &src, "2.0.0"), Ok(true));
    assert_eq!(std::fs::read(dir.join("bin").join("pulse.exe")).unwrap(), b"v2");
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "the deploy ended the hold");
    // Now GUI B starts the (new) service.
    let client = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &info_path,
        |held| daemon_gate::spawn_acked(held, &mut fake_daemon_now(&dir), ACK_WAIT).map(drop),
        &ipc::judge_record,
        &GATE,
    )
    .expect("the service starts once the replacement is deployed");
    assert_eq!(client.proto, crate::protocol::PROTO);
    drop(client);
    stop_fake(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The marker's bounds: it holds until bin\ names the target, or until its
/// bound (a failed update must not keep the service down for ever; a bound
/// no clock could have written is expired); an ABORTED handoff (dropped)
/// removes it.
#[test]
fn an_update_marker_holds_only_until_deployed_or_expired_and_an_abort_removes_it() {
    use daemon_gate::{hold_verdict, UpdateHold, UpdatePending, UPDATE_HANDOFF_MAX};
    let m = UpdatePending { gen: "g".into(), from: "1.0.0".into(), to: "2.0.0".into(), pid: 1, until: 1000 };
    assert_eq!(hold_verdict(&m, None, 900), UpdateHold::Holds);
    assert_eq!(hold_verdict(&m, Some("1.0.0"), 900), UpdateHold::Holds, "the old version is still in bin\\");
    assert_eq!(hold_verdict(&m, Some("2.0.0"), 900), UpdateHold::Deployed);
    assert_eq!(hold_verdict(&m, None, 1000), UpdateHold::Expired);
    assert_eq!(hold_verdict(&m, None, 1000 - UPDATE_HANDOFF_MAX.as_secs() - 1), UpdateHold::Expired, "a clock that went back");
    let dir = temp_dir("abort");
    let h = daemon_gate::hand_off_update_with(&dir, "1.0.0", "2.0.0", Duration::from_secs(5)).unwrap();
    assert!(dir.join(daemon_gate::UPDATE_MARKER).exists());
    drop(h);
    assert!(!dir.join(daemon_gate::UPDATE_MARKER).exists(), "an aborted apply holds nothing");
    let g = acquire(&dir, Duration::from_secs(5)).expect("and released the gate");
    assert!(g.admit().is_ok());
    drop(g);
    let _ = std::fs::remove_dir_all(&dir);
}

/// R11-E: failing to open the gate is not coordination: nothing starts and
/// nothing quiesces (R10 proceeded "uncoordinated" on a CreateMutexW
/// failure).
#[test]
fn no_gate_is_no_start_and_no_quiesce() {
    let dir = temp_dir("nogate");
    std::fs::create_dir_all(dir.join("daemon-gate.lock")).unwrap(); // unopenable as a file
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
    assert_eq!(spawned.load(Ordering::SeqCst), 0, "a start without the gate: {err}");
    assert!(daemon_gate::quiesce_with(&dir, Duration::from_secs(2), &|| {}).is_err(), "no quiesce without the gate");
    assert!(daemon_gate::hand_off_update_with(&dir, "1", "2", Duration::from_secs(2)).is_err(), "no handoff without the gate");
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────────── E2: the gate's bounds ─────────────────────────

/// A start whose child cannot be ended: the ack is BOUNDED (no unbounded
/// wait), says why, and records the child, so no quiesce calls the service
/// stopped while it lives; once it has exited, quiesces proceed and the
/// record is gone.
#[test]
fn a_start_that_cannot_be_ended_is_bounded_and_keeps_quiesces_honest() {
    let dir = temp_dir("unended");
    let (child_tx, child_rx) = mpsc::channel();
    let (ack_tx, ack_rx) = mpsc::channel();
    let d = dir.clone();
    let starter = std::thread::spawn(move || {
        let held = acquire(&d, Duration::from_secs(5)).unwrap();
        let ack = daemon_gate::spawn_acked_with(
            &held,
            &mut fake_daemon(&d),
            Duration::from_millis(800),
            |child: &mut Child| child_tx.send((child.stdin.take().unwrap(), child.id())).unwrap(),
            &|_: &mut Child| Err(std::io::Error::other("refused by the test")),
        );
        let _ = ack_tx.send(ack.map_err(|e| e.to_string()));
    });
    let (stdin, pid) = child_rx.recv_timeout(Duration::from_secs(20)).expect("spawned");
    let reap = Reap::of(pid);
    let ack = ack_rx.recv_timeout(Duration::from_secs(20)).expect("the ack is bounded even when the child cannot be ended").unwrap();
    let Ack::Unended(why) = ack else { panic!("{ack:?}") };
    assert!(why.contains("could not be ended (refused by the test)") && why.contains("neither published"), "{why}");
    assert!(!reap.exited(), "premise: the child still runs");
    starter.join().unwrap();
    let err = daemon_gate::quiesce_with(&dir, Duration::from_secs(5), &|| {}).err().expect("not quiesced while it lives");
    assert!(err.to_string().contains(&format!("pid {pid}")), "{err}");
    drop(stdin); // its pause ends without "go": it exits
    assert!(reap.wait_exit(Duration::from_secs(10)));
    assert!(daemon_gate::quiesce_with(&dir, Duration::from_secs(5), &|| {}).is_ok(), "quiesced once it is gone");
    assert!(
        std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(daemon_gate::STRAY_PREFIX)),
        "the record went with it"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The shutdown exchange has ONE deadline: a peer that keeps answering and
/// never closes cannot hold the caller (and the gate it holds) past it.
#[test]
fn the_shutdown_exchange_has_one_overall_deadline() {
    let dir = temp_dir("chatty");
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let info = DaemonInfo { port: l.local_addr().unwrap().port(), token: "t".into(), pid: 0, proto: crate::protocol::PROTO };
    std::fs::write(dir.join("daemon.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let s2 = stop.clone();
    let sent = Arc::new(AtomicUsize::new(0));
    let sent2 = sent.clone();
    let (got_tx, got_rx) = mpsc::channel();
    let peer = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        // R12-E (Astra): the barrier is the peer's RECEIPT of the request
        // (Hello, then Shutdown), not the connect.
        let hello = crate::protocol::read_frame::<_, crate::protocol::C2D>(&mut s).unwrap();
        assert!(matches!(hello, crate::protocol::C2D::Hello { .. }));
        let shutdown = crate::protocol::read_frame::<_, crate::protocol::C2D>(&mut s).unwrap();
        assert!(matches!(shutdown, crate::protocol::C2D::Shutdown));
        got_tx.send(Instant::now()).unwrap();
        // The scenario's traffic (a chatty peer that never closes), not a
        // synchronization.
        while !s2.load(Ordering::SeqCst) && s.write_all(b"x").is_ok() {
            sent2.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let (tx, rx) = mpsc::channel();
    let p = dir.join("daemon.json");
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let r = ipc::request_shutdown_within(&p, Duration::from_millis(800));
        let _ = tx.send((r.map_err(|e| e.to_string()), t0, Instant::now()));
    });
    let got = got_rx.recv_timeout(Duration::from_secs(15)).expect("the peer received the shutdown request");
    let (r, t0, returned) = rx.recv_timeout(Duration::from_secs(15)).expect("the shutdown exchange returned while the peer kept answering");
    let sent_by_return = sent.load(Ordering::SeqCst);
    r.expect("the request was delivered: Ok");
    assert!(got <= returned, "returned before the peer had the request");
    let took = returned - t0;
    assert!(took >= Duration::from_millis(750), "it waited for the close, up to its one deadline (an immediate return proves nothing): {took:?}");
    assert!(took < Duration::from_secs(3), "and no longer: {took:?}");
    assert!(sent_by_return >= 5, "the peer kept sending throughout ({sent_by_return} writes by the return)");
    stop.store(true, Ordering::SeqCst);
    peer.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────── E3: install and uninstall ─────────────────────

enum Ev {
    /// The competing start found the gate held.
    Blocked,
    /// The competing start spawned a service.
    Spawned,
}

/// A competing GUI connect of `dir` (the production `connect_or_spawn_gated`)
/// on its own thread; its events arrive in order on the returned channel.
fn competitor(dir: &Path, gate: &'static SpawnGate) -> (mpsc::Receiver<Ev>, std::thread::JoinHandle<bool>) {
    let (ev_tx, ev_rx) = mpsc::channel();
    let (busy_tx, busy_rx) = mpsc::channel();
    *gate.1.lock().unwrap() = Some(busy_tx);
    let fwd = ev_tx.clone();
    std::thread::spawn(move || {
        while busy_rx.recv().is_ok() {
            let _ = fwd.send(Ev::Blocked);
        }
    });
    let info_path = dir.join("daemon.json");
    let h = std::thread::spawn(move || {
        let r = ipc::connect_or_spawn_gated(
            egui::Context::default(),
            &info_path,
            |_| {
                let _ = ev_tx.send(Ev::Spawned);
                anyhow::bail!("test: spawned")
            },
            &ipc::judge_record,
            gate,
        );
        *gate.1.lock().unwrap() = None; // ends the forwarder
        r.is_ok()
    });
    (ev_rx, h)
}

/// N10-5: `--install` holds the gate from its quiesce through the copy AND
/// the start: a GUI connect arriving in between waits (blocked), and gets
/// the INSTALLED service, which was started through `spawn_acked` (its
/// record names it when install returns).
#[test]
fn install_holds_the_gate_across_its_copy_and_acks_its_start() {
    let dir = temp_dir("install");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin").join("pulse.exe"), b"old").unwrap();
    let src = dir.join("pulse-new.exe");
    std::fs::write(&src, b"new").unwrap();
    static GATE: SpawnGate = SpawnGate::new();
    let comp = std::sync::Mutex::new(None);
    let ack = crate::install_in(
        &dir,
        "1.0.0",
        &[crate::DeployCopy { src, dst: dir.join("bin").join("pulse.exe") }],
        &mut fake_daemon_now(&dir),
        &|| {
            let (rx, h) = competitor(&dir, &GATE);
            match rx.recv_timeout(Duration::from_secs(20)).expect("the competing start acts") {
                Ev::Blocked => {}
                Ev::Spawned => panic!("a GUI started the old service between install's quiesce and its copy"),
            }
            *comp.lock().unwrap() = Some((rx, h));
        },
    )
    .unwrap();
    assert_eq!(ack, crate::Installed::Deployed(Ack::Ready), "the installed service is acked");
    let rec: DaemonInfo = serde_json::from_slice(&std::fs::read(dir.join("daemon.json")).unwrap()).expect("its record exists when install returns");
    let installed = Reap::of(rec.pid);
    assert!(!installed.exited(), "the installed service runs");
    assert_eq!(std::fs::read(dir.join("bin").join("pulse.exe")).unwrap(), b"new");
    let (rx, h) = comp.lock().unwrap().take().unwrap();
    assert!(h.join().unwrap(), "the waiting GUI connected to the installed service");
    assert!(rx.try_iter().all(|e| !matches!(e, Ev::Spawned)), "and started none of its own");
    stop_fake(&dir);
    drop(installed);
    let _ = std::fs::remove_dir_all(&dir);
}

/// N10-5: the uninstall hook holds the gate from its quiesce through the
/// delete of bin\: a GUI connect arriving in between waits.
#[test]
fn uninstall_holds_the_gate_across_its_delete() {
    let dir = temp_dir("uninstall");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin").join("pulse.exe"), b"old").unwrap();
    std::fs::write(dir.join("bin").join(".version"), b"1.0.0").unwrap();
    static GATE: SpawnGate = SpawnGate::new();
    let comp = std::sync::Mutex::new(None);
    let gone = crate::uninstall_bin_in(&dir, &|| {
        let (rx, h) = competitor(&dir, &GATE);
        match rx.recv_timeout(Duration::from_secs(20)).expect("the competing start acts") {
            Ev::Blocked => {}
            Ev::Spawned => panic!("a GUI started bin\\pulse.exe between the uninstall's quiesce and its delete"),
        }
        *comp.lock().unwrap() = Some((rx, h));
    });
    assert!(gone && !dir.join("bin").exists(), "bin\\ removed");
    let (_rx, h) = comp.lock().unwrap().take().unwrap();
    let _ = h.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

// ───────────────────── E2: the restore off the paint thread ─────────────────────

/// `restore_backup` (the settings verb, called on the paint thread) returns
/// AT ONCE while the service gate is held elsewhere; the restore waits for
/// the gate on its own thread, copies nothing until it has it, and its
/// outcome arrives afterwards.
#[test]
fn a_restore_never_waits_on_the_paint_thread() {
    use crate::gui::settings::UpdateProvider as _;
    let data = temp_dir("restore-data");
    let backup = temp_dir("restore-backup");
    std::fs::write(data.join("state.json"), b"current-state").unwrap();
    let restored = serde_json::to_vec(&crate::state::SharedState::default()).unwrap();
    std::fs::write(backup.join("state.json"), &restored).unwrap();
    let gate = acquire(&data, Duration::from_secs(5)).unwrap();
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let provider = crate::gui::update::VelopackUpdateProvider::for_restore_test(data.clone(), blocked_tx);
    let (ret_tx, ret_rx) = mpsc::channel();
    let b = backup.clone();
    let paint = std::thread::spawn(move || {
        let mut p = provider;
        let _ = ret_tx.send(p.restore_backup(&b));
        p
    });
    ret_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the paint thread's call returned while the gate was held elsewhere")
        .expect("the restore started");
    let mut p = paint.join().unwrap();
    blocked_rx.recv_timeout(Duration::from_secs(10)).expect("the restore waits for the gate, off the paint thread");
    assert!(p.take_restore_result().is_none(), "no outcome while it waits");
    assert_eq!(std::fs::read(data.join("state.json")).unwrap(), b"current-state", "nothing copied without the gate");
    drop(gate);
    assert_eq!(p.wait_restore(Duration::from_secs(30)), Some(Ok(())));
    assert_eq!(std::fs::read(data.join("state.json")).unwrap(), restored);
    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&backup);
}

// ───────────────────── E4: port ownership ─────────────────────

/// An older record (proto 14) naming `pid` on a silent loopback listener of
/// `listener`'s port.
fn older_record(dir: &Path, port: u16, pid: u32) -> PathBuf {
    let info = DaemonInfo { port, token: "old".into(), pid, proto: 14 };
    let p = dir.join("daemon.json");
    std::fs::write(&p, serde_json::to_vec(&info).unwrap()).unwrap();
    p
}

/// The listener evidence says the record's pid; the connection was accepted
/// by ANOTHER process: not that service (a stale record, a new service
/// starts), never "end it".
struct ListenerSaysServedBy(u32);
impl Judge for ListenerSaysServedBy {
    fn record(&self, i: &DaemonInfo) -> Judged {
        Judged { image: RecordedPid::Pulse, port: PortOwner::Pid(i.pid) }
    }
    fn served_by(&self, _: &DaemonInfo, _: &TcpStream) -> PortOwner {
        PortOwner::Pid(self.0)
    }
}

/// Astra 13: who accepted THIS connection decides. A listener row naming
/// the pid is not enough when another process accepted it; a DUAL-STACK
/// `[::]` listener is named by the connection it accepted (the real
/// tables); an IPv6-ONLY one is not the record's service at all.
#[test]
fn the_accepted_connection_decides_who_is_named() {
    let dir = temp_dir("served");
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let info_path = older_record(&dir, l.local_addr().unwrap().port(), 4_000_000_000);
    static GATE: SpawnGate = SpawnGate::new();
    let spawned = AtomicUsize::new(0);
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &info_path,
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("test: spawned")
        },
        &ListenerSaysServedBy(7),
        &GATE,
    )
    .err()
    .unwrap();
    assert_eq!(spawned.load(Ordering::SeqCst), 1, "another process accepted it: a stale record, a new service starts ({err})");
    assert!(ipc::skew_notice(&err).is_none(), "nobody is named: {err}");
    drop(l);
    // A dual-stack listener of THIS process, silent: named by the
    // connection it accepted (a v4-mapped row of the IPv6 table).
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
    s.set_only_v6(false).unwrap();
    s.bind(&"[::]:0".parse::<std::net::SocketAddr>().unwrap().into()).unwrap();
    s.listen(8).unwrap();
    let port = s.local_addr().unwrap().as_socket().unwrap().port();
    assert_eq!(portowner::server_of(&TcpStream::connect(("127.0.0.1", port)).unwrap()), PortOwner::Pid(std::process::id()));
    let info_path = older_record(&dir, port, std::process::id());
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &info_path,
        |_| panic!("never spawned over a live Pulse"),
        &|i: &DaemonInfo| Judged { image: RecordedPid::Pulse, port: portowner::listener_of(i.port) },
        &GATE,
    )
    .err()
    .unwrap();
    let notice = ipc::skew_notice(&err).expect("said");
    assert!(notice.contains(&format!("end it in Task Manager (pulse.exe, pid {})", std::process::id())), "{notice}");
    drop(s);
    // An IPv6-ONLY listener: unknown by the table, refused to 127.0.0.1: stale.
    let s = Socket::new(Domain::IPV6, Type::STREAM, None).unwrap();
    s.set_only_v6(true).unwrap();
    s.bind(&"[::]:0".parse::<std::net::SocketAddr>().unwrap().into()).unwrap();
    s.listen(8).unwrap();
    let port = s.local_addr().unwrap().as_socket().unwrap().port();
    let info_path = older_record(&dir, port, std::process::id());
    let spawned = AtomicUsize::new(0);
    let err = ipc::connect_or_spawn_gated(
        egui::Context::default(),
        &info_path,
        |_| {
            spawned.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("test: spawned")
        },
        &|i: &DaemonInfo| Judged { image: RecordedPid::Pulse, port: portowner::listener_of(i.port) },
        &GATE,
    )
    .err()
    .unwrap();
    assert_eq!(spawned.load(Ordering::SeqCst), 1, "an IPv6-only listener is not the record's service: {err}");
    drop(s);
    let _ = std::fs::remove_dir_all(&dir);
}
