//! R10-E / R11-E: starting and quiescing the service, coordinated ACROSS
//! processes, per data dir.
//!
//! R9's spawn gate was a mutex inside one GUI process, and its scope ended
//! when `.spawn()` returned, i.e. before the child had taken `daemon.lock`.
//! An update apply could then find no lock, call the service quiesced, and
//! hand off while the old child was still starting.
//!
//! THE GATE (R11-E) is an exclusive byte-range lock (`LockFileEx`) on
//! `<data dir>\daemon-gate.lock`, waited for on an overlapped handle so
//! every wait is bounded. R10 used a `Local\` named mutex; R11 chose neither
//! `Local\` nor `Global\`:
//! - the guarantee is per DATA DIR, and so is this lock: the same file is the
//!   same gate from every logon session, every desktop and every elevation
//!   (a `Local\` name is per session: two sessions of one user shared a data
//!   dir with no exclusion);
//! - `Global\` would cover sessions, but it is a machine-wide namespace that
//!   any other user can squat (the name is derived from a known path), and an
//!   elevated creator's object could refuse a non-elevated opener. The file
//!   lives in the user's own data dir, under its ACL, as `daemon.lock` does;
//! - there is no "could not create the gate, proceed uncoordinated" path any
//!   more: failing to open or lock the file is an error, and no start, quiesce
//!   or deploy proceeds without the gate.
//!
//! Holders:
//! - A STARTER holds it from before the spawn until the child has either
//!   published its own `daemon.json` (it holds `daemon.lock` by then), or
//!   exited. A child that does neither within the bound is ended, and its
//!   exit is waited for, BOUNDED; one whose exit cannot be seen is recorded
//!   (`start-unended.json`) so no quiesce calls the service stopped while it
//!   lives. This is the ready-or-exit acknowledgement.
//! - A QUIESCER takes it before asking the service to stop (the shutdown
//!   exchange has one overall deadline), and keeps it for as long as nothing
//!   may start: a restore or a deploy until its copy is done.
//! - An UPDATE keeps it until its process exits for the handoff, and before
//!   that writes `update-pending.json` UNDER it: a starter that takes the gate
//!   after the updating GUI has exited still finds the update in progress and
//!   starts nothing until the replacement binary is deployed (`bin\.version`
//!   names the target; the new GUI's bin-sync removes the marker) or the
//!   handoff's bound has passed (a failed update must not stop the service
//!   for ever).
//!
//! A process that dies holding the gate releases it (the handle closes).

use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{LockFileEx, UnlockFileEx, FILE_FLAG_OVERLAPPED, LOCKFILE_EXCLUSIVE_LOCK};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

use crate::protocol::DaemonInfo;

/// How long a starter waits for its child's ready-or-exit.
pub const ACK_WAIT: Duration = Duration::from_secs(10);
/// How long an ended child gets to be seen exiting.
pub const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long a starter waits for the gate (a quiescer, or another start).
pub const START_GATE_WAIT: Duration = Duration::from_secs(15);
/// How long a quiescer waits for the gate: longer than one start's whole
/// hold (its connect probe ≤ 4.5 s, ack ≤ 10 s, end ≤ 5 s).
pub const QUIESCE_GATE_WAIT: Duration = Duration::from_secs(30);
/// The Velopack uninstall hook is ended after 30 s: its quiesce waits less.
pub const UNINSTALL_GATE_WAIT: Duration = Duration::from_secs(12);
/// The whole shutdown exchange with a running service (connect, ask, read
/// until it closes): one deadline, however chatty the peer.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(4);
/// How long an update's handoff may hold starts after its GUI exited:
/// Velopack's updater waits ≤ 60 s for that exit, then swaps and relaunches;
/// the new GUI deploys at its boot.
pub const UPDATE_HANDOFF_MAX: Duration = Duration::from_secs(180);

const GATE_FILE: &str = "daemon-gate.lock";
pub(crate) const UPDATE_MARKER: &str = "update-pending.json";
pub(crate) const STRAY_START: &str = "start-unended.json";

/// The gate of one data dir, held until dropped.
pub struct GateHeld {
    file: File,
    dir: PathBuf,
}

/// An overlapped request's event, closed on drop.
struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: an event handle this guard created, closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn overlapped_at_zero(event: &Event) -> OVERLAPPED {
    OVERLAPPED { hEvent: event.0, ..Default::default() }
}

impl Drop for GateHeld {
    fn drop(&mut self) {
        // Unlock explicitly (closing the handle also releases it, but "when"
        // is then up to the system); the handle closes with `file`.
        let h = HANDLE(self.file.as_raw_handle());
        // SAFETY: a fresh manual-reset event; `ov` outlives the request,
        // which is waited to completion before the frame ends.
        unsafe {
            if let Ok(ev) = CreateEventW(None, true, false, None) {
                let ev = Event(ev);
                let mut ov = overlapped_at_zero(&ev);
                let mut n = 0u32;
                match UnlockFileEx(h, None, 1, 0, &mut ov) {
                    Ok(()) => {}
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                        let _ = GetOverlappedResult(h, &ov, &mut n, true);
                    }
                    Err(_) => {}
                }
            }
        }
    }
}

impl GateHeld {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Under the gate: why no service may be started now (an update was
    /// handed off and its replacement is not deployed yet), or None. An
    /// update marker that no longer holds (deployed, expired, unreadable)
    /// is removed here.
    pub fn start_refusal(&self) -> Option<String> {
        let path = self.dir.join(UPDATE_MARKER);
        let bytes = std::fs::read(&path).ok()?;
        let Ok(m) = serde_json::from_slice::<UpdatePending>(&bytes) else {
            log::warn!("{} is unreadable: ignored and removed", path.display());
            let _ = std::fs::remove_file(&path);
            return None;
        };
        let deployed = std::fs::read_to_string(self.dir.join("bin").join(".version")).ok();
        match hold_verdict(&m, deployed.as_deref().map(str::trim), unix_now()) {
            UpdateHold::Holds => Some(format!(
                "an update is being applied (v{} to v{}) — the service starts once it is deployed",
                m.from, m.to
            )),
            other => {
                log::info!("update marker for v{} no longer holds starts ({other:?}): removed", m.to);
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// Under the gate, after a successful deploy of `version` into bin\: an
    /// update marker for an update AWAY from `version` is done.
    pub fn deployed(&self, version: &str) {
        let path = self.dir.join(UPDATE_MARKER);
        let Some(m) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<UpdatePending>(&b).ok()) else {
            return;
        };
        if m.from != version {
            log::info!("update v{} to v{}: v{version} is deployed, starts are open again", m.from, m.to);
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Take the gate for `dir`, waiting at most `wait`, calling `on_blocked`
/// once when the gate is held elsewhere (another thread or process) and
/// this call is about to wait for it.
pub(crate) fn acquire_with(dir: &Path, wait: Duration, on_blocked: &dyn Fn()) -> anyhow::Result<GateHeld> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(GATE_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0x1 | 0x2) // FILE_SHARE_READ | FILE_SHARE_WRITE: every taker opens it
        .custom_flags(FILE_FLAG_OVERLAPPED.0)
        .open(&path)
        .with_context(|| format!("open the service gate {}", path.display()))?;
    let h = HANDLE(file.as_raw_handle());
    // SAFETY: a fresh unnamed manual-reset event, closed by the guard.
    let event = Event(unsafe { CreateEventW(None, true, false, None) }.context("create the gate's wait event")?);
    let mut ov = overlapped_at_zero(&event);
    // SAFETY: `ov` stays on this frame until the request has completed:
    // every pending path below ends in GetOverlappedResult(.., wait=true)
    // (after a cancel, if the bounded wait ran out).
    let owned = match unsafe { LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK, None, 1, 0, &mut ov) } {
        Ok(()) => true,
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
            log::info!("service gate busy (a start, a quiesce, a deploy or an update is in progress): waiting");
            on_blocked();
            let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: valid event and file handles; `ov` as above.
            unsafe {
                if WaitForSingleObject(event.0, ms) != WAIT_OBJECT_0 {
                    let _ = CancelIoEx(h, Some(&ov));
                }
                let mut n = 0u32;
                // Completed (granted, possibly just before the cancel) or
                // cancelled: either way the request is over.
                GetOverlappedResult(h, &ov, &mut n, true).is_ok()
            }
        }
        Err(e) => anyhow::bail!("could not lock the service gate {}: {e}", path.display()),
    };
    if !owned {
        anyhow::bail!("the service is being started or stopped elsewhere (waited {}s for its gate)", wait.as_secs());
    }
    Ok(GateHeld { file, dir: dir.to_path_buf() })
}

/// How a started child acknowledged.
#[derive(Debug, PartialEq, Eq)]
pub enum Ack {
    /// It published its own `daemon.json`: it holds the instance lock.
    Ready,
    /// It exited (a loser of the instance lock, or a failed start).
    Exited,
    /// It did neither in time: it was ended, and it has exited. The reason
    /// (what was seen of it) is logged and carried.
    Killed(String),
    /// It did neither in time and could not be seen exiting after it was
    /// told to end (or could not be told): it is recorded, so no quiesce
    /// claims the service stopped while it lives.
    Unended(String),
}

/// Start `cmd` with the gate held and wait for its ready-or-exit (bounded by
/// `wait`; past it the child is ended and its exit waited for, bounded).
/// Only once this returns may the gate be released.
pub fn spawn_acked(held: &GateHeld, cmd: &mut Command, wait: Duration) -> anyhow::Result<Ack> {
    spawn_acked_with(held, cmd, wait, |_| {}, &|c: &mut Child| c.kill())
}

/// `spawn_acked`, handing the fresh child to `on_spawned` first (tests hold
/// it paused through its stdin) and ending it with `end` (tests make that
/// fail).
pub(crate) fn spawn_acked_with(
    held: &GateHeld,
    cmd: &mut Command,
    wait: Duration,
    on_spawned: impl FnOnce(&mut Child),
    end: &dyn Fn(&mut Child) -> std::io::Result<()>,
) -> anyhow::Result<Ack> {
    let dir = held.dir();
    let info_path = dir.join("daemon.json");
    let before = std::fs::read(&info_path).ok();
    let mut child = cmd.spawn()?;
    on_spawned(&mut child);
    let pid = child.id();
    let deadline = Instant::now() + wait;
    let stuck = loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(Ack::Exited),
            Ok(None) => {}
            Err(e) => break format!("its state could not be read: {e}"),
        }
        let now = std::fs::read(&info_path).ok();
        if let Some(now) = &now {
            let published = before.as_deref() != Some(now.as_slice())
                && serde_json::from_slice::<DaemonInfo>(now).is_ok_and(|i| i.pid == pid);
            if published {
                return Ok(Ack::Ready);
            }
        }
        if Instant::now() >= deadline {
            break observed_record(before.as_deref(), now.as_deref());
        }
        // A start is a few hundred ms; this poll is not a synchronization
        // point (the child's own lock and record are).
        std::thread::sleep(Duration::from_millis(20));
    };
    let reason = format!(
        "the service start (pid {pid}) was ended: it neither published its daemon.json nor exited within {:.1}s ({stuck}); \
         a first start of a new pulse.exe can be that slow under an antivirus scan, and the next connect retries",
        wait.as_secs_f32()
    );
    log::warn!("{reason}");
    let ended = end(&mut child);
    if exited_within(&child, KILL_WAIT) {
        return Ok(Ack::Killed(reason));
    }
    record_stray(dir, pid);
    let why = match ended {
        Ok(()) => format!("it was told to end but was not seen exiting within {}s", KILL_WAIT.as_secs()),
        Err(e) => format!("it could not be ended ({e})"),
    };
    log::error!("service start (pid {pid}): {why}; recorded, so no quiesce calls the service stopped while it runs");
    Ok(Ack::Unended(format!("{reason}; {why}")))
}

/// What a start's record showed when its ack ran out (the kill reason).
fn observed_record(before: Option<&[u8]>, now: Option<&[u8]>) -> String {
    match now {
        None => "no daemon.json was written".into(),
        Some(b) if Some(b) == before => "daemon.json still holds the previous record".into(),
        Some(b) => match serde_json::from_slice::<DaemonInfo>(b) {
            Ok(i) => format!("daemon.json names pid {}, not this start", i.pid),
            Err(_) => "daemon.json is unreadable".into(),
        },
    }
}

/// Has `child` exited within `d` (bounded wait on its own handle)?
fn exited_within(child: &Child, d: Duration) -> bool {
    let ms = u32::try_from(d.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: the child's process handle, owned by `child` and valid here.
    unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) == WAIT_OBJECT_0 }
}

/// A start whose exit could not be seen: pid and creation time (so a reused
/// pid is never mistaken for it).
#[derive(Serialize, Deserialize)]
struct StrayStart {
    pid: u32,
    created: u64,
}

fn record_stray(dir: &Path, pid: u32) {
    let created = crate::daemon::procinfo::process_start_filetime(pid).unwrap_or(0);
    let body = serde_json::to_vec(&StrayStart { pid, created }).unwrap_or_default();
    if let Err(e) = std::fs::write(dir.join(STRAY_START), body) {
        log::error!("could not record the unended start (pid {pid}): {e}");
    }
}

/// Under the gate: the recorded unended start, if that very process still
/// runs (the record is removed once it does not).
fn stray_alive(dir: &Path) -> Option<u32> {
    let path = dir.join(STRAY_START);
    let bytes = std::fs::read(&path).ok()?;
    let alive = serde_json::from_slice::<StrayStart>(&bytes).ok().filter(|s| {
        crate::daemon::procinfo::process_start_filetime(s.pid) == Some(s.created)
            && crate::daemon::procinfo::ProcWatch::new(s.pid).alive()
    });
    match alive {
        Some(s) => Some(s.pid),
        None => {
            let _ = std::fs::remove_file(&path);
            None
        }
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
    let (held, stopped) = quiesce_held(dir, gate_wait, on_blocked)?;
    stopped.map_err(anyhow::Error::msg)?;
    Ok(held)
}

/// The quiesce for deploys (install, uninstall, bin-sync): the gate, held
/// whatever the stop's outcome (Err: the gate could not be had), and
/// whether the service is stopped (Err: why not). A deploy keeps the gate
/// across its copy or delete either way; its copy is the honest failure.
pub(crate) fn quiesce_held(
    dir: &Path,
    gate_wait: Duration,
    on_blocked: &dyn Fn(),
) -> anyhow::Result<(GateHeld, Result<(), String>)> {
    let held = acquire_with(dir, gate_wait, on_blocked)?;
    // May simply not be running.
    let _ = crate::gui::ipc::request_shutdown_within(&dir.join("daemon.json"), SHUTDOWN_WAIT);
    let lock_path = dir.join("daemon.lock");
    let mut free = false;
    for _ in 0..50 {
        if !lock_path.exists() || std::fs::remove_file(&lock_path).is_ok() {
            free = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !free {
        return Ok((held, Err(format!("the service still holds {}", lock_path.display()))));
    }
    if let Some(pid) = stray_alive(dir) {
        return Ok((held, Err(format!("a service start (pid {pid}) could not be ended and may still take the service's lock"))));
    }
    Ok((held, Ok(())))
}

/// The persisted update-in-progress record (`update-pending.json`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct UpdatePending {
    /// This handoff's generation.
    pub gen: String,
    pub from: String,
    pub to: String,
    /// The GUI that handed off (it exits for the updater).
    pub pid: u32,
    /// Unix seconds after which it no longer holds starts.
    pub until: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpdateHold {
    Holds,
    /// bin\ holds the target version: the replacement is ready.
    Deployed,
    /// Past its bound (or a bound no clock could have written).
    Expired,
}

/// (pure) Does an update marker still hold starts?
pub(crate) fn hold_verdict(m: &UpdatePending, deployed: Option<&str>, now: u64) -> UpdateHold {
    if deployed == Some(m.to.as_str()) {
        return UpdateHold::Deployed;
    }
    if now >= m.until || m.until - now > UPDATE_HANDOFF_MAX.as_secs() {
        return UpdateHold::Expired;
    }
    UpdateHold::Holds
}

/// An update's hold on starts: the gate, and the marker written under it.
/// Dropped (an aborted apply): the marker is removed and the gate released.
/// `exit` ends the process holding both: the gate is released by the exit,
/// the marker stays until the replacement is deployed.
pub struct UpdateHandoff {
    gate: GateHeld,
}

impl UpdateHandoff {
    /// End this process for the updater (the handoff).
    pub fn exit(self, code: i32) -> ! {
        std::process::exit(code)
    }
}

impl Drop for UpdateHandoff {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.gate.dir().join(UPDATE_MARKER));
    }
}

/// Quiesce the service for an update from `from` to `to` and persist the
/// update-in-progress record under the gate (see the module doc).
pub fn hand_off_update(dir: &Path, from: &str, to: &str) -> anyhow::Result<UpdateHandoff> {
    hand_off_update_with(dir, from, to, QUIESCE_GATE_WAIT)
}

pub(crate) fn hand_off_update_with(dir: &Path, from: &str, to: &str, gate_wait: Duration) -> anyhow::Result<UpdateHandoff> {
    let gate = quiesce_with(dir, gate_wait, &|| {})?;
    let m = UpdatePending {
        gen: uuid::Uuid::new_v4().to_string(),
        from: from.into(),
        to: to.into(),
        pid: std::process::id(),
        until: unix_now() + UPDATE_HANDOFF_MAX.as_secs(),
    };
    let path = dir.join(UPDATE_MARKER);
    let tmp = dir.join(format!("{UPDATE_MARKER}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&m)?).and_then(|()| std::fs::rename(&tmp, &path)).with_context(|| {
        let _ = std::fs::remove_file(&tmp);
        format!("record the update in {}", path.display())
    })?;
    log::info!("update v{from} to v{to}: starts are held (gen {}) until it is deployed", m.gen);
    Ok(UpdateHandoff { gate })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::mpsc;

    pub(crate) fn acquire(dir: &Path, wait: Duration) -> anyhow::Result<GateHeld> {
        acquire_with(dir, wait, &|| {})
    }

    pub(crate) fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tc-r10e-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A child of the gate tests (not a test): a fake service of `dir` that
    /// is PAUSED BEFORE IT TAKES THE LOCK until a line arrives on stdin
    /// (unless `PULSE_R10E_FAKE_NOPAUSE` is set), then does what a daemon
    /// does in order (exclusive `daemon.lock`, bind, `daemon.json` with its
    /// pid) and serves; a `Shutdown` writes the `shutdown-received` marker
    /// and exits. A lost lock exits at once.
    #[test]
    #[ignore = "a child process of the gate tests"]
    fn fake_daemon_child() {
        let Some(dir) = std::env::var_os("PULSE_R10E_FAKE_DAEMON").map(std::path::PathBuf::from) else {
            return;
        };
        // A safety bound: never outlive a broken test.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(9);
        });
        if std::env::var_os("PULSE_R10E_FAKE_NOPAUSE").is_none() {
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            if line.trim() != "go" {
                std::process::exit(4);
            }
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
    pub(crate) fn fake_daemon(dir: &Path) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["gui::daemon_gate::tests::fake_daemon_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PULSE_R10E_FAKE_DAEMON", dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    }

    /// Ends a child by its own process handle (opened while it is known
    /// alive, so never another process), whatever the test's outcome.
    pub(crate) struct Reap(HANDLE);
    impl Reap {
        pub(crate) fn of(pid: u32) -> Reap {
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE};
            // SAFETY: plain open; the handle is closed in Drop.
            Reap(
                unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                    .expect("open the child"),
            )
        }
        /// Has the child exited (now, without waiting)?
        pub(crate) fn exited(&self) -> bool {
            // SAFETY: valid handle.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }
        pub(crate) fn wait_exit(&self, d: Duration) -> bool {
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
                        spawn_acked_with(
                            held,
                            &mut fake_daemon(&dir),
                            ACK_WAIT,
                            |child| {
                                spawned_tx.send((child.stdin.take().unwrap(), child.id())).unwrap();
                            },
                            &|c: &mut Child| c.kill(),
                        )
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
                drop(res);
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
    /// (Exited); a child that neither starts nor exits in time is ended, has
    /// exited when the ack returns, and the reason says what was seen
    /// (Killed, R11-E: the reason is logged and carried).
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
        let ack = spawn_acked_with(
            &held,
            &mut fake_daemon(&dir),
            ACK_WAIT,
            |child| {
                writeln!(child.stdin.take().unwrap(), "go").unwrap();
            },
            &|c: &mut Child| c.kill(),
        )
        .unwrap();
        assert_eq!(ack, Ack::Exited);
        drop(lock);
        // Never released: ended at the bound, and gone by the ack.
        let mut reap = None;
        let mut paused_stdin = None;
        let ack = spawn_acked_with(
            &held,
            &mut fake_daemon(&dir),
            Duration::from_millis(1500),
            |child| {
                reap = Some(Reap::of(child.id()));
                paused_stdin = child.stdin.take();
            },
            &|c: &mut Child| c.kill(),
        )
        .unwrap();
        let Ack::Killed(reason) = ack else { panic!("ended: {ack:?}") };
        assert!(reap.as_ref().unwrap().exited(), "an ended start has exited when the ack returns");
        assert!(
            reason.contains("neither published its daemon.json nor exited within 1.5s")
                && reason.contains("no daemon.json was written")
                && reason.contains("antivirus"),
            "the kill's reason is said: {reason}"
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A gate taken by one thread blocks another, which is told (once) and
    /// proceeds when it is released; the gate is the data dir's own file
    /// (any spelling of the dir is the same gate; different dirs never
    /// share one).
    #[test]
    fn the_gate_excludes_across_threads() {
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
        let d = Path::new(&format!("{}\\", dir.display().to_string().to_uppercase())).to_path_buf();
        let waiter = std::thread::spawn(move || {
            let g = acquire_with(&d, START_GATE_WAIT, &move || blocked_tx.send(()).unwrap());
            g.is_ok()
        });
        blocked_rx.recv_timeout(Duration::from_secs(10)).expect("the second taker (another spelling of the dir) is told the gate is busy");
        release_tx.send(()).unwrap();
        assert!(waiter.join().unwrap(), "it gets the gate once released");
        owner.join().unwrap();
        // Another dir: its own gate, free while this one is held.
        let g = acquire(&dir, START_GATE_WAIT).unwrap();
        let other = dir.join("other");
        let (tx, rx) = mpsc::channel();
        let o = other.clone();
        std::thread::spawn(move || {
            let r = acquire_with(&o, Duration::from_secs(5), &|| panic!("another dir's gate is not this one")).is_ok();
            tx.send(r).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
        drop(g);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
