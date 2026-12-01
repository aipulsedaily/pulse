//! R10-E: starting and quiescing the service, coordinated ACROSS processes.
//!
//! R9's spawn gate was a mutex inside one GUI process, and its scope ended
//! when `.spawn()` returned, i.e. before the child had taken `daemon.lock`.
//! An update apply (in this GUI or another one: GUIs have no instance lock)
//! could then find no lock, call the service quiesced, and hand off while
//! the old child was still starting. That child then took the lock behind
//! the update.
//!
//! The gate here is a named mutex per data dir (`Local\Pulse-daemon-gate-…`):
//! - A STARTER holds it from before the spawn until the child has either
//!   published its own `daemon.json` (it holds `daemon.lock` by then: the
//!   daemon takes the lock before it binds), or exited. A child that does
//!   neither within the bound is killed and waited for, so "exited" is a
//!   fact. This is the ready-or-exit acknowledgement. The ack needs nothing
//!   from the child but what every generation does (`daemon.json` names its
//!   pid), so an older `bin\pulse.exe` is covered too.
//! - A QUIESCER takes it before asking the service to stop, and keeps it for
//!   as long as nothing may start: the update apply until this process
//!   exits (the handoff), a restore or a bin-sync until its copy is done.
//!   A process that dies holding it abandons it, and the next waiter
//!   proceeds (WAIT_ABANDONED is ownership).
//!
//! The mutex is owned by a THREAD, so a held gate is `!Send` and released on
//! the thread that took it.

use std::marker::PhantomData;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

use crate::protocol::DaemonInfo;

/// How long a starter waits for its child's ready-or-exit.
pub const ACK_WAIT: Duration = Duration::from_secs(10);
/// How long a starter waits for the gate (a quiescer, or another start).
pub const START_GATE_WAIT: Duration = Duration::from_secs(15);
/// How long a quiescer waits for the gate: one start's whole ack, and more.
pub const QUIESCE_GATE_WAIT: Duration = Duration::from_secs(20);

/// The gate, held by this thread until dropped.
pub struct GateHeld {
    /// None: the gate could not be created (an elevated Pulse created it and
    /// this one may not open it); the work proceeds uncoordinated, as before
    /// R10, rather than never starting the service.
    h: Option<HANDLE>,
    /// A mutex is released by the thread that owns it: never sent away.
    _thread: PhantomData<*const ()>,
}

impl Drop for GateHeld {
    fn drop(&mut self) {
        if let Some(h) = self.h {
            // SAFETY: `h` is this thread's owned mutex handle, released
            // and closed exactly once.
            unsafe {
                let _ = ReleaseMutex(h);
                let _ = CloseHandle(h);
            }
        }
    }
}

/// The gate's name for a data dir: the same dir, spelled the same way by
/// `state::data_dir()` in every process, gives the same name; sandboxes
/// (TC_DATA_DIR) never share the real profile's gate.
pub(crate) fn gate_name(dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let key = abs.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let sum = Sha256::digest(key.as_bytes());
    let hex: String = sum[..12].iter().map(|b| format!("{b:02x}")).collect();
    format!("Local\\Pulse-daemon-gate-{hex}")
}

/// Take the gate for `dir`, waiting at most `wait`, calling `on_blocked`
/// once when the gate is held elsewhere (another thread or process) and
/// this call is about to wait for it.
pub(crate) fn acquire_with(dir: &Path, wait: Duration, on_blocked: &dyn Fn()) -> anyhow::Result<GateHeld> {
    let name: Vec<u16> = gate_name(dir).encode_utf16().chain([0]).collect();
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let h = match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => h,
        Err(e) => {
            log::warn!("the service gate is unavailable ({e}): proceeding without cross-process coordination");
            return Ok(GateHeld { h: None, _thread: PhantomData });
        }
    };
    // SAFETY: `h` is a valid mutex handle until closed below or by the guard.
    let mut rc = unsafe { WaitForSingleObject(h, 0) };
    if rc == WAIT_TIMEOUT {
        log::info!("service gate busy (a start or a quiesce is in progress): waiting");
        on_blocked();
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: as above.
        rc = unsafe { WaitForSingleObject(h, ms) };
    }
    if rc == WAIT_OBJECT_0 || rc == WAIT_ABANDONED {
        return Ok(GateHeld { h: Some(h), _thread: PhantomData });
    }
    // SAFETY: not owned; only the handle is closed.
    unsafe {
        let _ = CloseHandle(h);
    }
    if rc == WAIT_TIMEOUT {
        anyhow::bail!("the service is being started or stopped elsewhere (waited {}s)", wait.as_secs());
    }
    anyhow::bail!("could not wait for the service gate ({:#x})", rc.0)
}

/// How a started child acknowledged.
#[derive(Debug, PartialEq, Eq)]
pub enum Ack {
    /// It published its own `daemon.json`: it holds the instance lock.
    Ready,
    /// It exited (a loser of the instance lock, or a failed start).
    Exited,
    /// It did neither in time: it was killed, and it has exited.
    Killed,
}

/// Start `cmd` with the gate held and wait for its ready-or-exit (bounded by
/// `wait`; past it the child is killed and waited for). Only once this
/// returns may the gate be released.
pub fn spawn_acked(held: &GateHeld, dir: &Path, cmd: &mut Command, wait: Duration) -> anyhow::Result<Ack> {
    spawn_acked_with(held, dir, cmd, wait, |_| {})
}

/// `spawn_acked`, handing the fresh child to `on_spawned` first (tests hold
/// it paused through its stdin).
pub(crate) fn spawn_acked_with(
    _held: &GateHeld,
    dir: &Path,
    cmd: &mut Command,
    wait: Duration,
    on_spawned: impl FnOnce(&mut Child),
) -> anyhow::Result<Ack> {
    let info_path = dir.join("daemon.json");
    let before = std::fs::read(&info_path).ok();
    let mut child = cmd.spawn()?;
    on_spawned(&mut child);
    let deadline = Instant::now() + wait;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(Ack::Exited);
        }
        if let Ok(now) = std::fs::read(&info_path) {
            let published = before.as_deref() != Some(now.as_slice())
                && serde_json::from_slice::<DaemonInfo>(&now).is_ok_and(|i| i.pid == child.id());
            if published {
                return Ok(Ack::Ready);
            }
        }
        if Instant::now() >= deadline {
            log::warn!("the service (pid {}) neither started nor exited within {}s: ending it", child.id(), wait.as_secs());
            let _ = child.kill();
            child.wait()?;
            return Ok(Ack::Killed);
        }
        // A start is a few hundred ms; this poll is not a synchronization
        // point (the child's own lock and record are).
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stop the service of `dir` and keep anything from starting one until the
/// returned gate drops: take the gate (waiting out a start in progress, up
/// to its ack), ask the service to shut down, and wait until `daemon.lock`
/// is free. None when the gate or the stop could not be had.
pub fn quiesce(dir: &Path) -> Option<GateHeld> {
    match quiesce_with(dir, QUIESCE_GATE_WAIT, &|| {}) {
        Ok(held) => Some(held),
        Err(e) => {
            log::warn!("quiesce: {e}");
            None
        }
    }
}

/// `quiesce` with an explicit gate bound and the gate's `on_blocked`.
pub(crate) fn quiesce_with(dir: &Path, gate_wait: Duration, on_blocked: &dyn Fn()) -> anyhow::Result<GateHeld> {
    let held = acquire_with(dir, gate_wait, on_blocked)?;
    // May simply not be running.
    let _ = crate::gui::ipc::request_shutdown_at(&dir.join("daemon.json"));
    let lock_path = dir.join("daemon.lock");
    for _ in 0..50 {
        if !lock_path.exists() || std::fs::remove_file(&lock_path).is_ok() {
            return Ok(held);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!("the service still holds {}", lock_path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::mpsc;

    pub(crate) fn acquire(dir: &Path, wait: Duration) -> anyhow::Result<GateHeld> {
        acquire_with(dir, wait, &|| {})
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tc-r10e-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A child of the gate tests (not a test): a fake service of `dir` that
    /// is PAUSED BEFORE IT TAKES THE LOCK until a line arrives on stdin, then
    /// does what a daemon does in order (exclusive `daemon.lock`, bind,
    /// `daemon.json` with its pid) and serves; a `Shutdown` writes the
    /// `shutdown-received` marker and exits. A lost lock exits at once.
    #[test]
    #[ignore = "a child process of the gate tests"]
    fn fake_daemon_child() {
        use std::os::windows::fs::OpenOptionsExt;
        let Some(dir) = std::env::var_os("PULSE_R10E_FAKE_DAEMON").map(std::path::PathBuf::from) else {
            return;
        };
        // A safety bound: never outlive a broken test.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(9);
        });
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        if line.trim() != "go" {
            std::process::exit(4);
        }
        let Ok(_lock) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join("daemon.lock"))
        else {
            std::process::exit(3);
        };
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let info = DaemonInfo {
            port: l.local_addr().unwrap().port(),
            token: "fake".into(),
            pid: std::process::id(),
            proto: crate::protocol::PROTO,
        };
        std::fs::write(dir.join("daemon.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        for conn in l.incoming() {
            let Ok(mut s) = conn else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                while let Ok(msg) = crate::protocol::read_frame::<_, crate::protocol::C2D>(&mut s) {
                    if matches!(msg, crate::protocol::C2D::Shutdown) {
                        std::fs::write(dir.join("shutdown-received"), b"1").unwrap();
                        std::process::exit(0);
                    }
                }
            });
        }
    }

    /// The fake service as a command (this test binary, that one test).
    fn fake_daemon(dir: &Path) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["gui::daemon_gate::tests::fake_daemon_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PULSE_R10E_FAKE_DAEMON", dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    }

    /// Ends the fake child by its own process handle (opened while it is
    /// known alive, so never another process), whatever the test's outcome.
    struct Reap(HANDLE);
    impl Reap {
        fn of(pid: u32) -> Reap {
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE};
            // SAFETY: plain open; the handle is closed in Drop.
            Reap(unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) }.expect("open the child"))
        }
        /// Has the child exited (now, without waiting)?
        fn exited(&self) -> bool {
            // SAFETY: valid handle.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }
        fn wait_exit(&self, d: Duration) -> bool {
            // SAFETY: valid handle.
            unsafe { WaitForSingleObject(self.0, d.as_millis() as u32) == WAIT_OBJECT_0 }
        }
    }
    impl Drop for Reap {
        fn drop(&mut self) {
            // SAFETY: valid handle; terminating an exited process is a no-op error.
            unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(self.0, 1);
                let _ = CloseHandle(self.0);
            }
        }
    }

    enum Seen {
        /// The quiescer found the gate held and is about to wait for it.
        Blocked,
        /// The quiescer returned: success, and whether the service it
        /// stopped had been asked to shut down by then.
        Returned { ok: bool, shut_down: bool },
    }

    /// THE UPDATE RACE (Astra R9): a start is under way and its child is
    /// paused BEFORE it takes `daemon.lock`. An update's quiesce must not
    /// call the service stopped while that child can still start: it waits
    /// for the start's ready-or-exit, and then stops the service that
    /// started. Drives the production connect (`connect_or_spawn_gated`,
    /// which takes the gate and calls `spawn_acked_with`) against the
    /// production `quiesce_with`. Deterministic: the quiescer either reports
    /// that it is blocked on the gate (and only then is the child released)
    /// or returns, and a return while the child is still paused is the bug.
    #[test]
    fn an_update_quiesce_waits_for_a_start_under_way_to_ready_or_exit() {
        let dir = temp_dir("race");
        let info_path = dir.join("daemon.json");
        let (spawned_tx, spawned_rx) = mpsc::channel();
        let starter = {
            let dir = dir.clone();
            let info_path = info_path.clone();
            std::thread::spawn(move || {
                static GATE: crate::gui::ipc::SpawnGate = crate::gui::ipc::SpawnGate::new();
                let _ = crate::gui::ipc::connect_or_spawn_gated(
                    egui::Context::default(),
                    &info_path,
                    |held| {
                        spawn_acked_with(held, &dir, &mut fake_daemon(&dir), ACK_WAIT, |child| {
                            spawned_tx.send((child.stdin.take().unwrap(), child.id())).unwrap();
                        })
                        .map(drop)
                    },
                    &crate::gui::ipc::judge_record,
                    &GATE,
                );
            })
        };
        // The child exists and is paused before its lock.
        let (mut stdin, child_pid) = spawned_rx.recv_timeout(Duration::from_secs(20)).expect("the start spawned its child");
        let reap = Reap::of(child_pid);
        let (seen_tx, seen_rx) = mpsc::channel();
        let quiescer = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                let blocked = seen_tx.clone();
                let res = quiesce_with(&dir, QUIESCE_GATE_WAIT, &move || {
                    let _ = blocked.send(Seen::Blocked);
                });
                let shut_down = dir.join("shutdown-received").exists();
                let _ = seen_tx.send(Seen::Returned { ok: res.is_ok(), shut_down });
                drop(res); // the gate is released on this thread
            })
        };
        match seen_rx.recv_timeout(Duration::from_secs(30)).expect("the quiescer acts") {
            Seen::Returned { ok, .. } => {
                panic!("the quiesce returned (ok={ok}) while a started child was paused before its lock: the old service can start behind it")
            }
            Seen::Blocked => {}
        }
        // Only now does the child go on: lock, record, ack.
        writeln!(stdin, "go").unwrap();
        drop(stdin);
        match seen_rx.recv_timeout(Duration::from_secs(30)).expect("the quiescer returns") {
            Seen::Returned { ok, shut_down } => {
                assert!(ok, "the quiesce succeeded");
                assert!(shut_down, "the service that started was the one asked to stop");
            }
            Seen::Blocked => panic!("blocked twice"),
        }
        assert!(reap.wait_exit(Duration::from_secs(10)), "the started service has exited");
        assert!(!dir.join("daemon.lock").exists() || std::fs::remove_file(dir.join("daemon.lock")).is_ok(), "nothing holds the lock");
        quiescer.join().unwrap();
        starter.join().unwrap();
        drop(reap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The ack's other outcomes: a child that loses the instance lock exits
    /// (Exited); a child that neither starts nor exits in time is killed and
    /// has exited when the ack returns (Killed).
    #[test]
    fn a_start_acks_by_its_exit_or_is_ended() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir("ack");
        // Another service holds the lock: the child is a loser.
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(dir.join("daemon.lock"))
            .unwrap();
        let held = acquire(&dir, START_GATE_WAIT).unwrap();
        let ack = spawn_acked_with(&held, &dir, &mut fake_daemon(&dir), ACK_WAIT, |child| {
            writeln!(child.stdin.take().unwrap(), "go").unwrap();
        })
        .unwrap();
        assert_eq!(ack, Ack::Exited);
        drop(lock);
        // Never released: killed at the bound, and gone by the ack.
        let mut reap = None;
        let mut paused_stdin = None;
        let ack = spawn_acked_with(&held, &dir, &mut fake_daemon(&dir), Duration::from_millis(1500), |child| {
            reap = Some(Reap::of(child.id()));
            paused_stdin = child.stdin.take();
        })
        .unwrap();
        assert_eq!(ack, Ack::Killed);
        assert!(reap.as_ref().unwrap().exited(), "a killed start has exited when the ack returns");
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gate taken by one thread blocks another, which is told (once) and
    /// proceeds when it is released; an abandoned gate (its owner ended
    /// without releasing) is ownership, not an error.
    #[test]
    fn the_gate_excludes_across_threads_and_survives_an_abandoning_owner() {
        let dir = temp_dir("gate");
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let d = dir.clone();
        let owner = std::thread::spawn(move || {
            let g = acquire(&d, START_GATE_WAIT).unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(g);
        });
        held_rx.recv().unwrap();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let d = dir.clone();
        let waiter = std::thread::spawn(move || {
            let g = acquire_with(&d, START_GATE_WAIT, &move || blocked_tx.send(()).unwrap());
            g.is_ok()
        });
        blocked_rx.recv_timeout(Duration::from_secs(10)).expect("the second taker is told the gate is busy");
        release_tx.send(()).unwrap();
        assert!(waiter.join().unwrap(), "it gets the gate once released");
        owner.join().unwrap();
        // Abandoned: the owner thread ends holding it.
        let d = dir.clone();
        std::thread::spawn(move || std::mem::forget(acquire(&d, START_GATE_WAIT).unwrap())).join().unwrap();
        assert!(acquire(&dir, Duration::from_secs(5)).is_ok(), "an abandoned gate is taken");
        // Different dirs never share a gate.
        assert_ne!(gate_name(&dir), gate_name(&dir.join("other")));
        assert_eq!(gate_name(&dir), gate_name(Path::new(&format!("{}\\", dir.display().to_string().to_uppercase()))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
