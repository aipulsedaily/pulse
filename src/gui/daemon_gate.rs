//! R10-E / R11-E / R12-E: starting and quiescing the service, coordinated
//! ACROSS processes, per data dir.
//!
//! R9's spawn gate was a mutex inside one GUI process, and its scope ended
//! when `.spawn()` returned, i.e. before the child had taken `daemon.lock`.
//! An update apply could then find no lock, call the service quiesced, and
//! hand off while the old child was still starting.
//!
//! THE GATE is an exclusive byte-range lock (`LockFileEx`) on
//! `<data dir>\daemon-gate.lock`:
//! - the guarantee is per DATA DIR, and so is this lock: the same file is the
//!   same gate from every logon session, every desktop and every elevation
//!   (a `Local\` name is per session; a `Global\` one is a machine-wide
//!   namespace any user can squat). The file lives in the user's own data
//!   dir, under its ACL, as `daemon.lock` does;
//! - there is no "could not open the gate, proceed uncoordinated" path:
//!   failing to open or lock the file is an error, and no start, quiesce or
//!   deploy proceeds without the gate;
//! - R12-E: every wait for it is a sequence of NON-BLOCKING lock attempts
//!   (`LOCKFILE_FAIL_IMMEDIATELY` on a synchronous handle) against one
//!   monotonic deadline. Nothing is ever queued in the kernel, so there is no
//!   cancellation to wait for and no pending unlock in `Drop` (R11 waited on
//!   an overlapped request with `GetOverlappedResult(.., wait)` after a
//!   cancel whose result it ignored).
//!
//! THE ADMISSION DECISION (R12-E) is one function, `GateHeld::admit`, made
//! under the gate by every independent starter: a GUI's connect, `--install`,
//! and a `--daemon` process nobody admitted (the HKCU Run key at logon, a
//! hand start). It refuses while an update's handoff holds starts, and while
//! any recorded unended start is alive OR cannot be verified gone. A starter
//! that admitted a child (`spawn_acked`) writes `start-admission.json` (a
//! fresh nonce) under its gate and hands the nonce to the child; the child
//! (`admit_daemon`, first thing in `--daemon`) is let in by that nonce for as
//! long as its starter's ack is under way. Any other `--daemon` takes the
//! gate itself, is admitted by the same decision, and keeps the gate until it
//! has published its `daemon.json` (it holds `daemon.lock` by then) or exits.
//!
//! Holders:
//! - A STARTER holds it from before the spawn until the child has either
//!   published its own `daemon.json`, or exited. A child that does neither
//!   within the bound is ended, and its exit is waited for, BOUNDED; one
//!   whose exit cannot be seen is recorded (one `start-unended.<pid>.<t>.json`
//!   per child, never overwritten) so no quiesce calls the service stopped,
//!   and no start is admitted, while it lives or cannot be verified gone.
//! - A QUIESCER takes it before asking the service to stop (the shutdown
//!   exchange has one overall deadline), and keeps it for as long as nothing
//!   may start: a restore or a deploy until its copy is done. A deploy whose
//!   quiesce FAILED replaces and removes nothing (R12-E).
//! - An UPDATE keeps it until its process exits for the handoff, and before
//!   that writes `update-pending.json` UNDER it (refused while another
//!   handoff holds). A starter that takes the gate after the updating GUI
//!   has exited still finds the update in progress and starts nothing until
//!   the update's exact TARGET is deployed (`bin\.version` names it, or a
//!   deploy of that version ends it, compared by the generation it read) or
//!   the handoff's bound has passed (a failed update must not stop the
//!   service for ever). An aborted handoff removes only its own generation.
//!
//! A process that dies holding the gate releases it (the handle closes).

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, FILETIME, HANDLE, STILL_ACTIVE, WAIT_OBJECT_0};
use windows::Win32::Storage::FileSystem::{LockFileEx, UnlockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
use windows::Win32::System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::System::IO::OVERLAPPED;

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
/// Between two non-blocking attempts at a busy gate (a poll of a lock
/// attempt, not a synchronization point: the lock is).
const GATE_POLL: Duration = Duration::from_millis(15);

const GATE_FILE: &str = "daemon-gate.lock";
pub(crate) const UPDATE_MARKER: &str = "update-pending.json";
/// The prefix of the unended-start records: R11's single
/// `start-unended.json` (still read) and R12's one record per child.
pub(crate) const STRAY_PREFIX: &str = "start-unended";
const ADMISSION_FILE: &str = "start-admission.json";
/// The nonce a starter hands the child it admitted (`--daemon` reads it).
pub const ADMISSION_ENV: &str = "PULSE_START_ADMISSION";
/// A `--daemon` that took the gate itself and did not publish its record
/// within the ack bound ends itself with this code.
pub const EXIT_UNACKED: i32 = 75;

/// An update's handoff holds starts (or deploys of another version): said
/// to the user as it is, never as "the daemon is unreachable".
#[derive(Debug)]
pub struct UpdateHeld(pub String);

impl std::fmt::Display for UpdateHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UpdateHeld {}

/// A recorded start could not be ended and is alive, or cannot be verified
/// gone: nothing is started (or replaced) behind it.
#[derive(Debug)]
pub struct UnendedStart(pub String);

impl std::fmt::Display for UnendedStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnendedStart {}

/// The gate of one data dir, held until dropped.
pub struct GateHeld {
    file: File,
    dir: PathBuf,
}

/// A kernel handle this module opened, closed on drop.
struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this guard owns, closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl Drop for GateHeld {
    fn drop(&mut self) {
        // Unlock explicitly (closing the handle also releases it, but "when"
        // is then up to the system); the handle closes with `file`. The
        // handle is synchronous: the unlock completes before the call
        // returns, nothing is left pending.
        let mut ov = OVERLAPPED::default();
        // SAFETY: a valid synchronous file handle; `ov` lives on this frame
        // and the call does not outlive it.
        unsafe {
            let _ = UnlockFileEx(HANDLE(self.file.as_raw_handle()), None, 1, 0, &mut ov);
        }
    }
}

fn update_text(m: &UpdatePending) -> String {
    format!("an update is being applied (v{} to v{}) — the service starts once it is deployed", m.from, m.to)
}

fn read_marker(dir: &Path) -> Option<Result<UpdatePending, ()>> {
    let bytes = std::fs::read(dir.join(UPDATE_MARKER)).ok()?;
    Some(serde_json::from_slice::<UpdatePending>(&bytes).map_err(drop))
}

/// Remove the update marker only if it is still generation `gen` (the
/// compare and the remove in one gate hold: every writer holds the gate).
fn remove_marker_if(dir: &Path, gen: &str) -> bool {
    match read_marker(dir) {
        Some(Ok(m)) if m.gen == gen => std::fs::remove_file(dir.join(UPDATE_MARKER)).is_ok(),
        _ => false,
    }
}

impl GateHeld {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// THE admission decision (R12-E), under the gate, for every
    /// independent starter: Err(`UpdateHeld`) while an update's handoff
    /// holds starts; Err(`UnendedStart`) while a recorded unended start is
    /// alive or cannot be verified gone.
    pub fn admit(&self) -> anyhow::Result<()> {
        if let Some(m) = self.holding_update() {
            return Err(UpdateHeld(update_text(&m)).into());
        }
        if let Err(why) = live_strays(&self.dir) {
            return Err(UnendedStart(why).into());
        }
        Ok(())
    }

    /// The update whose handoff holds starts now, if any. A marker that no
    /// longer holds (deployed, expired) is removed, by the generation read
    /// here; an unreadable one (no Pulse writes one: tmp + rename) too.
    fn holding_update(&self) -> Option<UpdatePending> {
        let path = self.dir.join(UPDATE_MARKER);
        let m = match read_marker(&self.dir)? {
            Ok(m) => m,
            Err(()) => {
                log::warn!("{} is unreadable: ignored and removed", path.display());
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        let deployed = std::fs::read_to_string(self.dir.join("bin").join(".version")).ok();
        match hold_verdict(&m, deployed.as_deref().map(str::trim), unix_now()) {
            UpdateHold::Holds => Some(m),
            other => {
                log::info!("update marker for v{} (gen {}) no longer holds starts ({other:?}): removed", m.to, m.gen);
                remove_marker_if(&self.dir, &m.gen);
                None
            }
        }
    }

    /// Under the gate, before deploying `version` into bin\: refused while
    /// an update to ANOTHER version holds starts (R12-E: a third version's
    /// deploy neither replaces the update's bin\ nor ends its hold).
    pub fn may_deploy(&self, version: &str) -> anyhow::Result<()> {
        match self.holding_update() {
            Some(m) if m.to != version => Err(UpdateHeld(format!("{}; v{version} is not deployed over it", update_text(&m))).into()),
            _ => Ok(()),
        }
    }

    /// Under the gate, after a successful deploy of `version` into bin\:
    /// the update whose exact TARGET this is, is done (removed by the
    /// generation read in this same hold). Any other update still holds.
    pub fn deployed(&self, version: &str) {
        let Some(Ok(m)) = read_marker(&self.dir) else {
            return;
        };
        if m.to == version && remove_marker_if(&self.dir, &m.gen) {
            log::info!("update v{} to v{} (gen {}): deployed, starts are open again", m.from, m.to, m.gen);
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// One NON-BLOCKING attempt at the gate: Ok(true) taken, Ok(false) held
/// elsewhere (another handle: another thread or process).
fn try_lock(file: &File) -> std::io::Result<bool> {
    let mut ov = OVERLAPPED::default();
    // SAFETY: a valid synchronous handle; with FAIL_IMMEDIATELY the call
    // returns at once (granted or refused), `ov` outlives it.
    match unsafe { LockFileEx(HANDLE(file.as_raw_handle()), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, None, 1, 0, &mut ov) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_LOCK_VIOLATION.to_hresult() => Ok(false),
        Err(e) => Err(std::io::Error::other(e)),
    }
}

/// Take the gate for `dir`, waiting at most `wait`, calling `on_blocked`
/// once when the gate is held elsewhere (another thread or process) and
/// this call is about to wait for it.
pub(crate) fn acquire_with(dir: &Path, wait: Duration, on_blocked: &dyn Fn()) -> anyhow::Result<GateHeld> {
    use std::os::windows::fs::OpenOptionsExt;
    let deadline = Instant::now() + wait;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(GATE_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0x1 | 0x2) // FILE_SHARE_READ | FILE_SHARE_WRITE: every taker opens it
        .open(&path)
        .with_context(|| format!("open the service gate {}", path.display()))?;
    let mut told = false;
    loop {
        if try_lock(&file).with_context(|| format!("could not lock the service gate {}", path.display()))? {
            return Ok(GateHeld { file, dir: dir.to_path_buf() });
        }
        if !told {
            told = true;
            log::info!("service gate busy (a start, a quiesce, a deploy or an update is in progress): waiting");
            on_blocked();
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!("the service is being started or stopped elsewhere (waited {:.1}s for its gate)", wait.as_secs_f32());
        }
        std::thread::sleep(GATE_POLL.min(left));
    }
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
    /// claims the service stopped, and no start is admitted, while it lives.
    Unended(String),
}

/// The record a starter writes under its gate for the child it admitted;
/// removed (by its nonce) when the ack is over, still under the gate.
#[derive(Serialize, Deserialize)]
pub(crate) struct AdmissionRecord {
    pub nonce: String,
    /// The starter (pid and creation time): an admission whose starter is
    /// gone (it crashed mid-ack, its gate went with it) admits nothing.
    pub starter: u32,
    pub starter_created: u64,
}

struct Admitted<'a> {
    dir: &'a Path,
    nonce: String,
}

impl<'a> Admitted<'a> {
    fn write(dir: &'a Path) -> anyhow::Result<Self> {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        // SAFETY: the current-process pseudo handle needs no closing.
        let starter_created = handle_created(unsafe { windows::Win32::System::Threading::GetCurrentProcess() }).unwrap_or(0);
        let body = serde_json::to_vec(&AdmissionRecord { nonce: nonce.clone(), starter: std::process::id(), starter_created })?;
        write_replace(&dir.join(ADMISSION_FILE), &body).context("record the start's admission")?;
        Ok(Admitted { dir, nonce })
    }
}

impl Drop for Admitted<'_> {
    fn drop(&mut self) {
        if admission_is(self.dir, &self.nonce) {
            let _ = std::fs::remove_file(self.dir.join(ADMISSION_FILE));
        }
    }
}

/// Is `nonce` the current admission, issued by a starter that is still
/// alive (and so still holds the gate across its ack)?
fn admission_is(dir: &Path, nonce: &str) -> bool {
    std::fs::read(dir.join(ADMISSION_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<AdmissionRecord>(&b).ok())
        .is_some_and(|r| r.nonce == nonce && stray_state(&StrayStart { pid: r.starter, created: r.starter_created }) == StrayState::Alive)
}

/// tmp + rename: a reader sees the old file or the new one, never a torn one.
fn write_replace(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, body).and_then(|()| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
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
    // R12-E: the one admission decision, under this gate, for every starter.
    held.admit()?;
    let dir = held.dir();
    // The child is let in by this record's nonce while the ack runs; the
    // record goes when this returns (still under the gate).
    let admitted = Admitted::write(dir)?;
    cmd.env(ADMISSION_ENV, &admitted.nonce);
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
    record_stray(dir, &child);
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

/// How a `--daemon` process was let in.
#[derive(Debug, PartialEq, Eq)]
pub enum DaemonAdmission {
    /// Its starter admitted it under the starter's gate (the nonce it was
    /// handed is the current admission); the starter's ack covers it.
    ByStarter,
    /// Nobody admitted it (the Run key, a hand start): it took the gate,
    /// was admitted by the same decision, and keeps the gate (on a thread of
    /// its own) until it has published its record, or ends itself at the
    /// ack bound; its exit releases the gate too.
    UnderGate,
}

/// R12-E: the first thing a `--daemon` process does (main.rs, before the
/// daemon takes its instance lock). `nonce` is what its starter handed it
/// (`ADMISSION_ENV`), if anything.
pub fn admit_daemon(dir: &Path, nonce: Option<&str>, gate_wait: Duration) -> anyhow::Result<DaemonAdmission> {
    if let Some(n) = nonce {
        if admission_is(dir, n) {
            return Ok(DaemonAdmission::ByStarter);
        }
        log::warn!("this start's admission is not current (its starter's ack is over): admitted under the gate instead");
    }
    let held = acquire_with(dir, gate_wait, &|| {})?;
    held.admit()?;
    hold_until_published(held, std::process::id(), ACK_WAIT)?;
    Ok(DaemonAdmission::UnderGate)
}

/// The self-admitted start's own ack: the gate is held (on its own thread)
/// until `daemon.json` is newly this process's, or the process exits; past
/// `wait` the process ends itself, as a starter would have ended it.
fn hold_until_published(held: GateHeld, pid: u32, wait: Duration) -> anyhow::Result<()> {
    let info_path = held.dir().join("daemon.json");
    let before = std::fs::read(&info_path).ok();
    let deadline = Instant::now() + wait;
    std::thread::Builder::new()
        .name("start-gate".into())
        .spawn(move || loop {
            let now = std::fs::read(&info_path).ok();
            let published = now
                .as_deref()
                .is_some_and(|b| before.as_deref() != Some(b) && serde_json::from_slice::<DaemonInfo>(b).is_ok_and(|i| i.pid == pid));
            if published {
                drop(held);
                return;
            }
            if Instant::now() >= deadline {
                log::error!("this service start did not publish its daemon.json within {}s: it ends itself", wait.as_secs());
                std::process::exit(EXIT_UNACKED);
            }
            // Not a synchronization point: the record and the exit are.
            std::thread::sleep(Duration::from_millis(20));
        })
        .context("start the start's gate keeper")?;
    Ok(())
}

/// A start whose exit could not be seen: pid and creation time (so a reused
/// pid is never mistaken for it).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct StrayStart {
    pub pid: u32,
    pub created: u64,
}

/// A process handle's creation time (FILETIME as u64).
fn handle_created(h: HANDLE) -> Option<u64> {
    let (mut create, mut exit, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    // SAFETY: a valid process handle with (at least) limited query access.
    unsafe { GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some((u64::from(create.dwHighDateTime) << 32) | u64::from(create.dwLowDateTime))
}

/// Record an unended start: its OWN file (R12-E: R11 overwrote one record,
/// so a second unended start erased the first's). The creation time is
/// read from the child's own handle (full access: never denied).
pub(crate) fn record_stray(dir: &Path, child: &Child) {
    let pid = child.id();
    let created = handle_created(HANDLE(child.as_raw_handle())).unwrap_or(0);
    let path = dir.join(format!("{STRAY_PREFIX}.{pid}.{created}.json"));
    let body = serde_json::to_vec(&StrayStart { pid, created }).unwrap_or_default();
    if let Err(e) = write_replace(&path, &body) {
        log::error!("could not record the unended start (pid {pid}): {e}");
    }
}

/// What a recorded unended start is now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StrayState {
    /// No such process, it has exited, or the pid is another process's.
    Gone,
    /// That very process runs.
    Alive,
    /// It may run, and Pulse cannot tell (fails CLOSED: R11 took a denied
    /// open for "gone").
    Unverifiable(String),
}

/// Judged with `PROCESS_QUERY_LIMITED_INFORMATION` only (no
/// `PROCESS_VM_READ`, no `SYNCHRONIZE`): only proof of absence is Gone.
pub(crate) fn stray_state(s: &StrayStart) -> StrayState {
    // SAFETY: plain open; the handle is closed by `Owned`.
    let h = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, s.pid) } {
        Ok(h) => Owned(h),
        Err(e) if e.code() == ERROR_INVALID_PARAMETER.to_hresult() => return StrayState::Gone,
        Err(e) => return StrayState::Unverifiable(format!("it cannot be inspected ({e})")),
    };
    let created = handle_created(h.0);
    let mut code = 0u32;
    // SAFETY: valid handle with limited query access.
    let running = unsafe { GetExitCodeProcess(h.0, &mut code) }.map(|()| code == STILL_ACTIVE.0 as u32);
    match (created, running) {
        // The pid is another process's now: that start is gone.
        (Some(c), _) if s.created != 0 && c != s.created => StrayState::Gone,
        (_, Ok(false)) => StrayState::Gone,
        (Some(c), Ok(true)) if c == s.created => StrayState::Alive,
        (_, Ok(true)) => StrayState::Unverifiable("a process with its pid runs, and its creation time cannot be matched".into()),
        (_, Err(e)) => StrayState::Unverifiable(format!("its state cannot be read ({e})")),
    }
}

/// Under the gate: Err (why) while any recorded unended start is alive or
/// cannot be verified gone, or a record cannot be read (fail closed).
/// Records of starts that are gone are removed.
fn live_strays(dir: &Path) -> Result<(), String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("the unended-start records in {} cannot be listed ({e})", dir.display())),
    };
    let mut blocking = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(e) => e.path(),
            Err(e) => {
                blocking.push(format!("an unended-start record cannot be listed ({e})"));
                continue;
            }
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !(name.starts_with(STRAY_PREFIX) && name.ends_with(".json")) {
            continue;
        }
        let rec = std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<StrayStart>(&b).map_err(|e| e.to_string()));
        match rec {
            Err(e) => blocking.push(format!("an unended-start record ({}) cannot be read ({e})", path.display())),
            Ok(s) => match stray_state(&s) {
                StrayState::Gone => {
                    if let Err(e) = std::fs::remove_file(&path) {
                        log::warn!("the record of an ended start (pid {}) could not be removed: {e}", s.pid);
                    }
                }
                StrayState::Alive => blocking.push(format!("a service start (pid {}) could not be ended and may still take the service's lock", s.pid)),
                StrayState::Unverifiable(why) => blocking.push(format!("a service start (pid {}) could not be ended, and {why}", s.pid)),
            },
        }
    }
    if blocking.is_empty() {
        Ok(())
    } else {
        Err(format!("{}: end it in Task Manager, then reopen Pulse", blocking.join("; ")))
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

/// `quiesce` with an explicit gate bound and the gate's `on_blocked`. Err
/// when the gate could not be had OR the service could not be shown
/// stopped (R12-E: every deploy aborts then; R11 let install, uninstall and
/// bin-sync go on). The gate is released on Err.
pub(crate) fn quiesce_with(dir: &Path, gate_wait: Duration, on_blocked: &dyn Fn()) -> anyhow::Result<GateHeld> {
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
        anyhow::bail!("the service still holds {}", lock_path.display());
    }
    if let Err(why) = live_strays(dir) {
        return Err(UnendedStart(why).into());
    }
    Ok(held)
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

/// An update's hold on starts: the gate, and the marker (generation `gen`)
/// written under it. Dropped (an aborted apply): THAT generation's marker is
/// removed and the gate released. `exit` ends the process holding both: the
/// gate is released by the exit, the marker stays until the replacement is
/// deployed.
pub struct UpdateHandoff {
    gate: GateHeld,
    gen: String,
}

impl UpdateHandoff {
    /// End this process for the updater (the handoff).
    pub fn exit(self, code: i32) -> ! {
        std::process::exit(code)
    }
}

impl Drop for UpdateHandoff {
    fn drop(&mut self) {
        remove_marker_if(self.gate.dir(), &self.gen);
    }
}

/// Quiesce the service for an update from `from` to `to` and persist the
/// update-in-progress record under the gate (see the module doc).
pub fn hand_off_update(dir: &Path, from: &str, to: &str) -> anyhow::Result<UpdateHandoff> {
    hand_off_update_with(dir, from, to, QUIESCE_GATE_WAIT)
}

pub(crate) fn hand_off_update_with(dir: &Path, from: &str, to: &str, gate_wait: Duration) -> anyhow::Result<UpdateHandoff> {
    let gate = quiesce_with(dir, gate_wait, &|| {})?;
    // R12-E: one handoff at a time. A second one would replace the first's
    // marker while the first's updater still swaps, and its abort would then
    // remove the only hold.
    if let Some(m) = gate.holding_update() {
        return Err(UpdateHeld(format!("{} (handed off first; this update waits for it)", update_text(&m))).into());
    }
    let m = UpdatePending {
        gen: uuid::Uuid::new_v4().to_string(),
        from: from.into(),
        to: to.into(),
        pid: std::process::id(),
        until: unix_now() + UPDATE_HANDOFF_MAX.as_secs(),
    };
    let path = dir.join(UPDATE_MARKER);
    write_replace(&path, &serde_json::to_vec(&m)?).with_context(|| format!("record the update in {}", path.display()))?;
    log::info!("update v{from} to v{to}: starts are held (gen {}) until it is deployed", m.gen);
    Ok(UpdateHandoff { gate, gen: m.gen })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::windows::fs::OpenOptionsExt;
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
        // R12-E: what `--daemon` does first (main.rs): admitted by its
        // starter's nonce, or under the gate by the same decision (said on
        // stdout, a barrier for tests that pipe it). Refused: exit 6,
        // before any lock.
        let nonce = std::env::var(ADMISSION_ENV).ok();
        match admit_daemon(&dir, nonce.as_deref(), Duration::from_secs(5)) {
            Ok(how) => {
                println!("admitted {how:?}");
                std::io::stdout().flush().unwrap();
            }
            Err(_) => std::process::exit(6),
        }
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

    /// A gate held elsewhere is waited for at most its bound, by non-blocking
    /// attempts (R12-E): the waiter is told it is blocked, and returns Err
    /// within the bound while the holder keeps it (a blocking lock call
    /// would never return here).
    #[test]
    fn a_held_gate_is_waited_for_only_until_its_deadline() {
        let dir = temp_dir("bound");
        let held = acquire(&dir, START_GATE_WAIT).unwrap();
        let (tx, rx) = mpsc::channel();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let d = dir.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let r = acquire_with(&d, Duration::from_millis(400), &move || blocked_tx.send(()).unwrap()).map(drop);
            let _ = tx.send((r.map_err(|e| e.to_string()), t0.elapsed()));
        });
        blocked_rx.recv_timeout(Duration::from_secs(10)).expect("the waiter says it is blocked (it never sits in the lock call)");
        let (r, took) = rx.recv_timeout(Duration::from_secs(10)).expect("the wait is bounded while the holder keeps the gate");
        let err = r.expect_err("not taken while held");
        assert!(err.contains("waited 0.4s"), "{err}");
        assert!(took >= Duration::from_millis(400), "it waited its bound: {took:?}");
        // The holder's drop returns at once and the gate is free.
        let t0 = Instant::now();
        drop(held);
        assert!(t0.elapsed() < Duration::from_secs(1));
        drop(acquire(&dir, Duration::from_millis(1)).expect("free after the holder's drop"));
        let _ = std::fs::remove_dir_all(&dir);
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
