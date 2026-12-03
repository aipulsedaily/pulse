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
//! gate itself and is admitted by the same decision.
//!
//! R13-E: EVERY admitted `--daemon` writes its own durable START
//! RESERVATION (`start-reserved.<pid>.<created>.json`) before it may go on to
//! the instance lock; a reservation it cannot write is a refusal. A child
//! admitted by its starter writes it while the starter's gate hold is proven
//! (checked before and after), so a starter that dies at once no longer
//! leaves the gate open behind a child that can still start. A self-admitted
//! start writes it under the gate and releases the gate at once: it owns its
//! startup through the reservation and then the instance lock, and is never
//! ended for being slow (R12 ended itself at 10 s). Until it has published
//! its `daemon.json` (or is gone), every admission refuses
//! (`StartUnderWay`: a connect waits for it by connecting) and every quiesce
//! waits for it, bounded by the QUIESCER's own deadline.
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
/// R13-E: the prefix of the start reservations, one per admitted `--daemon`
/// (`start-reserved.<pid>.<created>.json`), written durably by the start
/// itself BEFORE it may proceed to the instance lock.
pub(crate) const RESERVE_PREFIX: &str = "start-reserved";

/// R13-E: an admitted start has not yet published its record (it holds no
/// instance lock yet, or has not said so). Other callers wait for it,
/// bounded by their OWN deadline; it is never ended for being slow.
///
/// R14-E: it names the start (pid and creation time), so the GUI says "the
/// Pulse service is starting (pid N, Xs)…" and, past `START_PATIENCE`, that
/// it is not responding (`ipc::skew_notice`). The oldest pending start is
/// the one named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartUnderWay {
    pub pid: u32,
    /// The start's process creation time (FILETIME as u64).
    pub created: u64,
    pub text: String,
}

impl std::fmt::Display for StartUnderWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// R14-E: how long a start may go unpublished before the GUI calls it not
/// responding (a healthy start publishes in well under a second; a cold
/// first start under an antivirus scan in a few).
pub const START_PATIENCE: Duration = Duration::from_secs(30);

/// R14-E (pure): how long before `now` a process created at `created` was
/// created (both FILETIME u64, 100 ns units); zero if `now` is earlier.
pub fn age_of(created: u64, now: u64) -> Duration {
    Duration::from_nanos(now.saturating_sub(created).saturating_mul(100))
}

/// The current time as a FILETIME u64 (100 ns since 1601), the unit of
/// `GetProcessTimes`' creation time.
pub fn filetime_now() -> u64 {
    const UNIX_TO_1601_100NS: u64 = 116_444_736_000_000_000;
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    UNIX_TO_1601_100NS.saturating_add(u64::try_from(since.as_nanos() / 100).unwrap_or(u64::MAX))
}

impl std::error::Error for StartUnderWay {}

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

/// What reading the update marker found.
enum MarkerRead {
    /// There is none (NotFound: proof of absence).
    Absent,
    /// It exists and parses.
    Present(UpdatePending),
    /// It was read and does not parse (no Pulse writes one torn: tmp +
    /// rename).
    Corrupt,
    /// R13-E: it could not be READ (sharing, access, I/O): it may hold
    /// starts, and Pulse cannot tell. Never taken for absent (R12 did:
    /// `read(..).ok()?`).
    Unverifiable(String),
}

fn read_marker(dir: &Path) -> MarkerRead {
    match std::fs::read(dir.join(UPDATE_MARKER)) {
        Ok(bytes) => serde_json::from_slice::<UpdatePending>(&bytes).map_or(MarkerRead::Corrupt, MarkerRead::Present),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => MarkerRead::Absent,
        Err(e) => MarkerRead::Unverifiable(e.to_string()),
    }
}

/// Remove the update marker only if it is still generation `gen` (the
/// compare and the remove in one gate hold: every writer holds the gate).
fn remove_marker_if(dir: &Path, gen: &str) -> bool {
    match read_marker(dir) {
        MarkerRead::Present(m) if m.gen == gen => std::fs::remove_file(dir.join(UPDATE_MARKER)).is_ok(),
        _ => false,
    }
}

/// What holds starts, as read under the gate.
enum Holding {
    Nothing,
    Update(UpdatePending),
    /// The marker exists and cannot be read: fails CLOSED.
    Unverifiable(String),
}

fn unverifiable_text(dir: &Path, why: &str) -> String {
    format!(
        "an update record ({}) cannot be read ({why}): starts and deploys wait until it can be",
        dir.join(UPDATE_MARKER).display()
    )
}

/// R13-E: permission to deploy one version, from `GateHeld::may_deploy`,
/// carrying the update GENERATION that check saw (if any). Only this ends a
/// hold (`deployed`), and only that generation's: an update handed off
/// after the check (no Pulse can, under the gate; a foreign writer could)
/// is never ended by this deploy.
pub struct Deploy<'a> {
    held: &'a GateHeld,
    version: String,
    /// The handoff generation `may_deploy` saw targeting `version`.
    gen: Option<String>,
}

impl Deploy<'_> {
    /// After a successful deploy of `version` into bin\ (its `.version`
    /// committed last): the update whose exact target this is, and whose
    /// generation the check saw, is done.
    ///
    /// R16-E (Astra 14b): ONLY if bin\ now holds the handoff's whole file
    /// set (`handoff_deployed`: `.version` naming the target, `pulse.exe`
    /// AND `pulse-ctl.exe`), checked here, at the marker-clearing operation
    /// itself, for every deployer and every path (install and bin-sync, the
    /// already-deployed fast paths too). A deploy whose copy set lacked the
    /// controller (a package without its sibling) leaves the hold in place:
    /// it ends when a complete deploy lands, or at the handoff's bound.
    pub fn deployed(self) {
        let Some(gen) = self.gen else {
            return;
        };
        if !handoff_deployed(self.held.dir(), &self.version) {
            log::warn!("update to v{} (gen {gen}): bin\\ does not hold both executables of the target; the hold stays", self.version);
            return;
        }
        if remove_marker_if(self.held.dir(), &gen) {
            log::info!("update to v{} (gen {gen}): deployed, starts are open again", self.version);
        }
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
    ///
    /// R13-E: and while an admitted start has not yet published its record
    /// (`StartUnderWay`: it holds a durable reservation, whether or not its
    /// starter is still alive).
    pub fn admit(&self) -> anyhow::Result<()> {
        match self.holding_update() {
            Holding::Nothing => {}
            Holding::Update(m) => return Err(UpdateHeld(update_text(&m)).into()),
            Holding::Unverifiable(why) => return Err(UpdateHeld(unverifiable_text(&self.dir, &why)).into()),
        }
        live_starts(&self.dir).refusal()
    }

    /// The update whose handoff holds starts now, if any. A marker that no
    /// longer holds (deployed, expired) is removed, by the generation read
    /// here; a corrupt one (no Pulse writes one: tmp + rename) too. One that
    /// cannot be READ holds (R13-E: unverifiable, not absent).
    fn holding_update(&self) -> Holding {
        let path = self.dir.join(UPDATE_MARKER);
        let m = match read_marker(&self.dir) {
            MarkerRead::Absent => return Holding::Nothing,
            MarkerRead::Present(m) => m,
            // R14-E (Astra 12): a marker that does not parse is
            // UNVERIFIABLE, not settled (R13 removed it as if the handoff
            // were over): it holds for as long as ANY handoff could have
            // held, judged by when it was written (its own `until` cannot be
            // read), and only then is removed.
            MarkerRead::Corrupt => {
                let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                if corrupt_marker_holds(modified, SystemTime::now()) {
                    log::warn!("{} does not parse: it holds (unverifiable) until a handoff's bound has passed", path.display());
                    return Holding::Unverifiable("it does not parse".into());
                }
                log::warn!("{} does not parse and is older than any handoff's bound: removed", path.display());
                let _ = std::fs::remove_file(&path);
                return Holding::Nothing;
            }
            MarkerRead::Unverifiable(why) => {
                log::warn!("{} cannot be read ({why}): it holds", path.display());
                return Holding::Unverifiable(why);
            }
        };
        // R14-E (Astra 12): the target is deployed by THE deployed predicate
        // (its `.version` committed AND its executable there), never by the
        // version string alone.
        //
        // R15-E (Astra 14): over the WHOLE file set an update supplies:
        // every Velopack package carries pulse-ctl.exe beside pulse.exe
        // (installer/publish.ps1), and the deploy that ends a handoff copies
        // both (R14 checked pulse.exe alone, so a missing controller
        // released the hold). The sources are not known here (the update's
        // GUI has exited): each target must exist; their bytes were checked
        // by that deploy before it committed `.version` (`verify_copies`).
        let deployed = handoff_deployed(&self.dir, &m.to);
        match hold_verdict(&m, deployed.then_some(m.to.as_str()), unix_now()) {
            UpdateHold::Holds => Holding::Update(m),
            other => {
                log::info!("update marker for v{} (gen {}) no longer holds starts ({other:?}): removed", m.to, m.gen);
                remove_marker_if(&self.dir, &m.gen);
                Holding::Nothing
            }
        }
    }

    /// Under the gate, before deploying `version` into bin\ (R13-E: and
    /// before anything is quiesced for it): refused while an update to
    /// ANOTHER version holds starts (R12-E: a third version's deploy neither
    /// replaces the update's bin\ nor ends its hold), or while the update
    /// record cannot be read. The permission carries the generation seen.
    pub fn may_deploy(&self, version: &str) -> anyhow::Result<Deploy<'_>> {
        let gen = match self.holding_update() {
            Holding::Nothing => None,
            Holding::Update(m) if m.to != version => {
                return Err(UpdateHeld(format!("{}; v{version} is not deployed over it", update_text(&m))).into())
            }
            Holding::Update(m) => Some(m.gen),
            Holding::Unverifiable(why) => return Err(UpdateHeld(unverifiable_text(&self.dir, &why)).into()),
        };
        Ok(Deploy { held: self, version: version.to_string(), gen })
    }
}

/// R15-E/R16-E (Astra 14): THE handoff's "its target is deployed": bin\'s
/// `.version` names `version` and BOTH executables every package carries
/// are there. One predicate for the reader (`holding_update`) and the
/// marker-clearing operation (`Deploy::deployed`).
fn handoff_deployed(dir: &Path, version: &str) -> bool {
    let bin = dir.join("bin");
    let (exe, ctl) = (bin.join("pulse.exe"), bin.join("pulse-ctl.exe"));
    is_deployed(&bin, version, &[(&exe, None), (&ctl, None)])
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// R14-E (pure): does an update marker that does not parse still hold? For
/// as long as any handoff could hold (`UPDATE_HANDOFF_MAX`) after it was
/// written; a write time that cannot be read holds; one further in the
/// future than that bound (a clock that went back) does not.
pub(crate) fn corrupt_marker_holds(modified: Option<SystemTime>, now: SystemTime) -> bool {
    match modified {
        None => true,
        Some(m) => match now.duration_since(m) {
            Ok(age) => age < UPDATE_HANDOFF_MAX,
            Err(ahead) => ahead.duration() <= UPDATE_HANDOFF_MAX,
        },
    }
}

/// R14-E (Astra 12): THE deployed predicate, for every caller that decides
/// whether bin\ already holds `version` (install and bin-sync, both under
/// the gate and BEFORE anything is stopped; the update hold's "its target
/// is deployed"). True only when `bin\.version` names `version` (committed
/// last by every deploy, after every file it supplied succeeded) AND every
/// file in `files` is there: `(target, intended source)`, where a source
/// means the target must hold exactly its source's bytes (same-version
/// repair), and None that it must exist as a file.
///
/// R15-E (Astra 14, Neon 1 F5, Neon 2 R14-5): "holds its source's bytes" is
/// decided by CONTENT, never by length and write time (R14's shortcut took
/// two same-length files with the same write time for one, so a same-
/// version repair, or an archive that keeps timestamps, could leave other
/// bytes installed for good). Two ways only:
/// - the deployment manifest (`bin\.deployed.json`) vouches for the pair:
///   a byte-for-byte comparison of THIS source and THIS target succeeded
///   while both had exactly the identities they have now (`FileKey`: volume,
///   128-bit file ID, length, write time AND change time). Any difference in
///   any of them, on either side, is no vouching. Reading that identity
///   opens each file for its attributes only and reads no content, so a GUI
///   boot over an unchanged deployment reads nothing (R14 measured 696 ms
///   for the cold read of 2 x 28.6 MB);
/// - otherwise the files are compared byte for byte (lengths first), with
///   both identities read before and after: equal bytes under unchanged
///   identities are deployed, and the pair is recorded in the manifest.
///
/// A target or source whose identity cannot be read, or which cannot be
/// read when it must be compared, is NOT deployed (the deploy runs; the
/// hold keeps holding). A target vouched for by the manifest is not opened
/// for its content, so a target whose identity is unchanged but whose data
/// became unreadable (an ACL changed — which itself changes the change time
/// on NTFS) is judged by the comparison that vouched for it.
pub(crate) fn is_deployed(bin: &Path, version: &str, files: &[(&Path, Option<&Path>)]) -> bool {
    std::fs::read_to_string(bin.join(".version")).is_ok_and(|v| v.trim() == version)
        && files.iter().all(|(dst, src)| match src {
            Some(s) if s != dst => same_content(bin, s, dst),
            _ => dst.is_file(),
        })
}

/// R15-E: after a deploy's copies, BEFORE its `.version` is committed: every
/// copied target must hold its source's bytes (compared in full under
/// unchanged identities, and then recorded in the manifest, so the next
/// boot decides it without a read). Err names the first target that does
/// not.
pub(crate) fn verify_copies(bin: &Path, files: &[(&Path, Option<&Path>)]) -> Result<(), String> {
    for (dst, src) in files {
        if let Some(s) = src.filter(|s| s != dst) {
            if !same_content(bin, s, dst) {
                return Err(format!("{} does not hold the bytes of {} after its copy", dst.display(), s.display()));
            }
        }
    }
    Ok(())
}

/// R15-E: the deployment manifest in bin\: pairs whose bytes were compared
/// equal, each under the identities both files had around the comparison.
pub(crate) const DEPLOY_MANIFEST: &str = ".deployed.json";
/// At most this many pairs are kept (one per target and source path).
const MANIFEST_PAIRS: usize = 8;

/// R15-E: a file's identity, read from its handle without reading content:
/// the volume, the 128-bit file ID, the length, the last-write time and the
/// change time (FILETIME units). Rewriting the bytes in place changes the
/// change time even when the write time is set back; a replacement by
/// rename or copy-over changes the file ID or the change time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileKey {
    pub vol: u64,
    pub id: String,
    pub len: u64,
    pub write: i64,
    pub change: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerifiedPair {
    dst: String,
    dst_key: FileKey,
    src: String,
    src_key: FileKey,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DeployManifest {
    pairs: Vec<VerifiedPair>,
}

/// R15-E: `p`'s identity (`FileKey`), or None when it is not a regular file
/// or its identity cannot be read. The handle asks for FILE_READ_ATTRIBUTES
/// only (no data access: no content is read, and no sharing mode of another
/// opener can refuse it).
pub(crate) fn file_key(p: &Path) -> Option<FileKey> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandleEx, FileBasicInfo, FileIdInfo, FileStandardInfo, FILE_BASIC_INFO, FILE_ID_INFO, FILE_STANDARD_INFO,
    };
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    #[cfg(test)]
    if tests::NO_IDENTITY.lock().iter().any(|q| q == p) {
        return None;
    }
    let f = std::fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES).share_mode(0x1 | 0x2 | 0x4).open(p).ok()?;
    let h = HANDLE(f.as_raw_handle());
    let mut basic = FILE_BASIC_INFO::default();
    let mut std_info = FILE_STANDARD_INFO::default();
    let mut id = FILE_ID_INFO::default();
    // SAFETY: a valid handle `f` owns for this frame; each buffer is the
    // class's own struct, sized by `size_of` of that struct.
    unsafe {
        GetFileInformationByHandleEx(h, FileBasicInfo, std::ptr::from_mut(&mut basic).cast(), std::mem::size_of::<FILE_BASIC_INFO>() as u32).ok()?;
        GetFileInformationByHandleEx(h, FileStandardInfo, std::ptr::from_mut(&mut std_info).cast(), std::mem::size_of::<FILE_STANDARD_INFO>() as u32).ok()?;
        GetFileInformationByHandleEx(h, FileIdInfo, std::ptr::from_mut(&mut id).cast(), std::mem::size_of::<FILE_ID_INFO>() as u32).ok()?;
    }
    if std_info.Directory || std_info.DeletePending {
        return None;
    }
    let hex: String = id.FileId.Identifier.iter().map(|b| format!("{b:02x}")).collect();
    Some(FileKey { vol: id.VolumeSerialNumber, id: hex, len: u64::try_from(std_info.EndOfFile).ok()?, write: basic.LastWriteTime, change: basic.ChangeTime })
}

fn read_manifest(bin: &Path) -> DeployManifest {
    std::fs::read(bin.join(DEPLOY_MANIFEST)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Does the manifest vouch for `src` (as `ks`) and `dst` (as `kd`)?
fn vouched(bin: &Path, src: &Path, ks: &FileKey, dst: &Path, kd: &FileKey) -> bool {
    let (s, d) = (src.to_string_lossy(), dst.to_string_lossy());
    read_manifest(bin).pairs.iter().any(|p| p.src == s && p.dst == d && p.src_key == *ks && p.dst_key == *kd)
}

/// Record that `src` (as `ks`) and `dst` (as `kd`) were compared equal. A
/// cache of facts that are each true on their own (any reader re-checks
/// both identities), so a lost concurrent update costs only a later
/// comparison; a write that fails is logged and costs the same.
fn record_pair(bin: &Path, src: &Path, ks: &FileKey, dst: &Path, kd: &FileKey) {
    let (s, d) = (src.to_string_lossy().into_owned(), dst.to_string_lossy().into_owned());
    let mut m = read_manifest(bin);
    m.pairs.retain(|p| !(p.src == s && p.dst == d));
    m.pairs.push(VerifiedPair { dst: d, dst_key: kd.clone(), src: s, src_key: ks.clone() });
    let excess = m.pairs.len().saturating_sub(MANIFEST_PAIRS);
    m.pairs.drain(..excess);
    let written = serde_json::to_vec(&m).map_err(std::io::Error::other).and_then(|b| crate::daemon::privfile::write_durable(&bin.join(DEPLOY_MANIFEST), &b, false));
    if let Err(e) = written {
        log::warn!("deploy manifest {} not written ({e}): the next check compares the bytes again", bin.join(DEPLOY_MANIFEST).display());
    }
}

/// R15-E: does `dst` hold exactly `src`'s bytes? Vouched for by the
/// manifest under both current identities, or compared in full while both
/// identities stayed the same (then recorded).
///
/// R16-E (Astra 14a): when either identity cannot be read (a volume or a
/// redirector without `FileIdInfo`), nothing can vouch for the pair and
/// nothing is recorded for it, but equal files are still equal: they are
/// compared through handles that hold both files still
/// (`same_bytes_held`). R15 returned false there, so `verify_copies` failed
/// every deploy to such a volume, for good.
fn same_content(bin: &Path, src: &Path, dst: &Path) -> bool {
    let (Some(ks), Some(kd)) = (file_key(src), file_key(dst)) else {
        log::info!("{} or {} has no file identity here: compared in full, not recorded", src.display(), dst.display());
        return same_bytes_held(src, dst);
    };
    if ks.len != kd.len {
        return false;
    }
    if vouched(bin, src, &ks, dst, &kd) {
        return true;
    }
    if !same_bytes(src, dst) {
        return false;
    }
    // Either file changed while it was compared: the bytes read prove
    // nothing about either one now.
    if file_key(src).as_ref() != Some(&ks) || file_key(dst).as_ref() != Some(&kd) {
        return false;
    }
    record_pair(bin, src, &ks, dst, &kd);
    true
}

/// Do two files hold the same bytes (lengths first, then streamed)? Always
/// a full read: identity is `same_content`'s, never this one's.
fn same_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (Ok(fa), Ok(fb)) = (File::open(a), File::open(b)) else {
        return false;
    };
    same_stream(fa, fb)
}

/// R16-E (Astra 14a): the comparison when no identity can be read: both
/// files are opened for reading with FILE_SHARE_READ only, so for as long
/// as both handles are open no one can write, truncate, rename over or
/// delete either one (each of those needs a sharing mode this open does
/// not grant), and an open that already holds one of those accesses makes
/// this open fail (not equal: the deploy runs, or the check is made again
/// next time). The bytes compared are therefore the files' bytes for the
/// whole comparison, with no identity to re-check.
fn same_bytes_held(a: &Path, b: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    let open = |p: &Path| std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(p);
    let (Ok(fa), Ok(fb)) = (open(a), open(b)) else {
        return false;
    };
    #[cfg(test)]
    tests::held_hook(b);
    same_stream(fa, fb)
}

/// Do two open files hold the same bytes (their lengths first)?
fn same_stream(mut fa: File, mut fb: File) -> bool {
    use std::io::Read as _;
    let (Ok(ma), Ok(mb)) = (fa.metadata(), fb.metadata()) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let Ok(n) = fa.read(&mut ba) else { return false };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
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

/// R13-E: an admitted start's durable claim, written by the `--daemon`
/// process ITSELF (it knows its own pid and creation time) before it may go
/// on to the instance lock. Until it has published its own `daemon.json`
/// (then the instance lock is its ownership) or is gone, every admission
/// and every quiesce sees it: a starter that dies after admitting it no
/// longer leaves the gate open behind a child that can still start.
///
/// R14-E (Astra 11): its pid AND creation time are the START'S IDENTITY,
/// and the start has published only once `daemon.json` names that same
/// identity (`publish_record` stamps the publisher's own). R13 compared a
/// token read at reservation time, and an UNREADABLE old record read as "no
/// baseline": an old record of a previous holder of the same pid, readable
/// later, then settled a live start that had published nothing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct StartReservation {
    pub pid: u32,
    pub created: u64,
}

pub(crate) fn reservation_path(dir: &Path, pid: u32, created: u64) -> PathBuf {
    dir.join(format!("{RESERVE_PREFIX}.{pid}.{created}.json"))
}

/// R14-E: the published service record (`daemon.json`): `DaemonInfo`, plus
/// what its publisher stamps (`publish_record`): the publishing process's
/// creation time (with its pid, the START IDENTITY a reservation and a
/// starter's ack are settled by) and its effective typed-ssh persistence
/// lane (the GUI offers the typed lane's session list only when it is on).
/// A record of an older Pulse has neither: it settles no start, and its
/// lane reads off.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ServiceRecord {
    #[serde(flatten)]
    pub info: DaemonInfo,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub typed_lane: bool,
}

impl ServiceRecord {
    /// Is this the record of the process `pid` created at `created`?
    pub(crate) fn is_of(&self, pid: u32, created: u64) -> bool {
        self.info.pid == pid && self.created == Some(created)
    }
}

/// R14-E: what reading `daemon.json` found.
pub(crate) enum RecordRead {
    Absent,
    Present(ServiceRecord),
    /// It cannot be read, or does not parse: it proves no identity (never
    /// taken for absent, never for anyone's publication).
    Unverifiable(String),
}

pub(crate) fn read_record(path: &Path) -> RecordRead {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice::<ServiceRecord>(&b).map_or_else(|e| RecordRead::Unverifiable(format!("it does not parse ({e})")), RecordRead::Present),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RecordRead::Absent,
        Err(e) => RecordRead::Unverifiable(e.to_string()),
    }
}

/// This process's creation time (its own pseudo handle: never denied).
pub(crate) fn self_created() -> Option<u64> {
    // SAFETY: the current-process pseudo handle needs no closing.
    handle_created(unsafe { windows::Win32::System::Threading::GetCurrentProcess() })
}

/// Write this process's start reservation DURABLY (written, flushed,
/// renamed into place). Any failure is a failure: the start is not
/// admitted.
pub(crate) fn reserve_self(dir: &Path) -> anyhow::Result<PathBuf> {
    let pid = std::process::id();
    let created = self_created().context("this start's creation time cannot be read: not reserved")?;
    let r = StartReservation { pid, created };
    let path = reservation_path(dir, pid, created);
    crate::daemon::privfile::write_durable(&path, &serde_json::to_vec(&r)?, false)
        .with_context(|| format!("this start's reservation ({}) could not be written: not admitted", path.display()))?;
    Ok(path)
}

/// R13-E: publish a service record (`daemon.json`) ATOMICALLY: written,
/// flushed and renamed over the old one, so a reader sees the old record or
/// the new one, never a torn one. A rename refused for a moment (a reader
/// that did not share delete) is retried, bounded.
///
/// R14-E: the record is STAMPED with the publishing process's own identity
/// (its creation time, beside the pid `info` carries) and its effective
/// typed-ssh lane (`ServiceRecord`). Called by the process that holds the
/// instance lock, for itself.
pub fn publish_record(path: &Path, info: &DaemonInfo) -> std::io::Result<()> {
    let rec = ServiceRecord { info: info.clone(), created: self_created(), typed_lane: typed_lane_advertised() };
    write_record(path, &serde_json::to_vec(&rec).map_err(std::io::Error::other)?)
}

/// R14-E: the typed-ssh persistence lane of this process (the daemon): its
/// own opt-in, `PULSE_TYPED_LANE` exactly `1`, the verdict every typed entry
/// point applies (`persist::typed_lane_flag`).
fn typed_lane_advertised() -> bool {
    crate::daemon::persist::typed_lane_flag(std::env::var(crate::daemon::persist::TYPED_LANE_ENV).ok().as_deref())
}

/// `publish_record`'s atomic write (tests also write foreign bodies with it).
pub(crate) fn write_record(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut last = None;
    for _ in 0..50 {
        match crate::daemon::privfile::write_durable(path, body, false) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        // A retry of a refused rename, not a synchronization point.
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("not written")))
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
    let mut child = cmd.spawn()?;
    on_spawned(&mut child);
    let pid = child.id();
    // R14-E (Astra 11): the child's identity, from its own handle (full
    // access). Ready only once daemon.json names THIS process, pid AND
    // creation time: R13 compared against a baseline read before the spawn,
    // and an unreadable baseline let an old record of the same pid pass.
    let created = handle_created(HANDLE(child.as_raw_handle()));
    if created.is_none() {
        log::warn!("service start (pid {pid}): its creation time cannot be read, so its publication cannot be proven");
    }
    let deadline = Instant::now() + wait;
    let stuck = loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(Ack::Exited),
            Ok(None) => {}
            Err(e) => break format!("its state could not be read: {e}"),
        }
        let now = read_record(&info_path);
        if let (RecordRead::Present(r), Some(c)) = (&now, created) {
            if r.is_of(pid, c) {
                return Ok(Ack::Ready);
            }
        }
        if Instant::now() >= deadline {
            break observed_record(&now, pid);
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
    let why = match ended {
        Ok(()) => format!("it was told to end but was not seen exiting within {}s", KILL_WAIT.as_secs()),
        Err(e) => format!("it could not be ended ({e})"),
    };
    // R13-E: a record that could not be written is a failure, never
    // "recorded" (its own reservation, if it got that far, still holds).
    if let Err(e) = record_stray(dir, &child) {
        log::error!("service start (pid {pid}): {why}; and it could NOT be recorded ({e:#})");
        anyhow::bail!("{reason}; {why}; and it could not be recorded ({e:#}): end it in Task Manager before starting Pulse again");
    }
    log::error!("service start (pid {pid}): {why}; recorded, so no quiesce calls the service stopped while it runs");
    Ok(Ack::Unended(format!("{reason}; {why}")))
}

/// What a start's record showed when its ack ran out (the kill reason).
fn observed_record(now: &RecordRead, pid: u32) -> String {
    match now {
        RecordRead::Absent => "no daemon.json was written".into(),
        RecordRead::Present(r) if r.info.pid == pid => "daemon.json names its pid but not this start's process (an older record)".into(),
        RecordRead::Present(r) => format!("daemon.json names pid {}, not this start", r.info.pid),
        RecordRead::Unverifiable(why) => format!("daemon.json cannot be read ({why})"),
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
    /// was admitted by the same decision, and reserved its start under it.
    UnderGate,
}

/// R12-E/R13-E: the first thing a `--daemon` process does (main.rs, before
/// the daemon takes its instance lock). `nonce` is what its starter handed
/// it (`ADMISSION_ENV`), if anything.
///
/// Either way it proceeds only once its DURABLE reservation is on disk
/// (`StartReservation`), and a reservation that cannot be written is a
/// refusal:
/// - by its starter: the nonce is current and the starter alive (so the
///   starter holds the gate across its ack), then the reservation is
///   written, then the SAME check again. Passing the second check proves
///   the reservation was on disk while the starter still held the gate:
///   every later gate holder sees it, even if the starter dies at once. A
///   second check that fails (the starter died, or its ack ended, while
///   this reserved) withdraws the reservation and takes the gate instead.
/// - under the gate: the same decision as every starter's (`admit`), the
///   reservation written under it, and the gate released at once. The
///   start then owns its startup through the reservation and, once it has
///   published, through the instance lock: it is never ended for being
///   slow (R12 ended itself at 10 s, which could lose autostart for a whole
///   logon); OTHER callers bound how long they wait for it.
pub fn admit_daemon(dir: &Path, nonce: Option<&str>, gate_wait: Duration) -> anyhow::Result<DaemonAdmission> {
    if let Some(n) = nonce {
        if admission_is(dir, n) {
            #[cfg(test)]
            tests::pause_point(tests::PAUSE_ADMIT_ENV, "paused-admit");
            let reserved = reserve_self(dir)?;
            if admission_is(dir, n) {
                return Ok(DaemonAdmission::ByStarter);
            }
            log::warn!("this start's starter ended its ack while it reserved: admitted under the gate instead");
            // Withdrawn before the gate (it would refuse this very start).
            // A withdrawal that fails leaves it, and the decision below
            // refuses: fail closed.
            let _ = std::fs::remove_file(&reserved);
        } else {
            log::warn!("this start's admission is not current (its starter's ack is over): admitted under the gate instead");
        }
    }
    let held = acquire_with(dir, gate_wait, &|| {})?;
    held.admit()?;
    reserve_self(dir)?;
    drop(held);
    Ok(DaemonAdmission::UnderGate)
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
///
/// R13-E: written DURABLY, and a write that fails is returned as a failure
/// (R12 logged it and its caller said "recorded").
pub(crate) fn record_stray(dir: &Path, child: &Child) -> anyhow::Result<()> {
    let pid = child.id();
    let path = stray_path(dir, child);
    let created = handle_created(HANDLE(child.as_raw_handle())).unwrap_or(0);
    let body = serde_json::to_vec(&StrayStart { pid, created })?;
    crate::daemon::privfile::write_durable(&path, &body, false).with_context(|| format!("record the unended start (pid {pid}) in {}", path.display()))
}

/// Where an unended start's record goes.
pub(crate) fn stray_path(dir: &Path, child: &Child) -> PathBuf {
    let created = handle_created(HANDLE(child.as_raw_handle())).unwrap_or(0);
    dir.join(format!("{STRAY_PREFIX}.{}.{created}.json", child.id()))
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

/// The starts that keep the service from being started or called stopped,
/// as read under the gate.
#[derive(Default)]
pub(crate) struct Starts {
    /// Unended starts alive or unverifiable, unreadable records: said, and
    /// nothing starts or is replaced behind them (fail closed).
    pub blocked: Vec<String>,
    /// Admitted starts that have not published yet: waited for (bounded by
    /// the waiter) or retried, never ended for being slow.
    pub pending: Vec<StartUnderWay>,
}

impl Starts {
    fn blocked_text(&self) -> String {
        format!("{}: end it in Task Manager, then reopen Pulse", self.blocked.join("; "))
    }

    /// The admission's verdict on them.
    fn refusal(&self) -> anyhow::Result<()> {
        if !self.blocked.is_empty() {
            return Err(UnendedStart(self.blocked_text()).into());
        }
        // R14-E: the OLDEST start is the one named (the one to end if it
        // never publishes); every pending one is in the text.
        if let Some(oldest) = self.pending.iter().min_by_key(|p| p.created) {
            let mut s = oldest.clone();
            s.text = self.pending.iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("; ");
            return Err(s.into());
        }
        Ok(())
    }
}

/// Under the gate: every unended-start record and every start reservation.
/// Records of starts that are gone, and reservations of starts that have
/// published their record (the instance lock is their ownership now), are
/// removed.
pub(crate) fn live_starts(dir: &Path) -> Starts {
    let mut s = Starts::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return s,
        Err(e) => {
            s.blocked.push(format!("the start records in {} cannot be listed ({e})", dir.display()));
            return s;
        }
    };
    let record = read_record(&dir.join("daemon.json"));
    for entry in entries {
        let path = match entry {
            Ok(e) => e.path(),
            Err(e) => {
                s.blocked.push(format!("a start record cannot be listed ({e})"));
                continue;
            }
        };
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !name.ends_with(".json") {
            continue;
        }
        if name.starts_with(STRAY_PREFIX) {
            let rec = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<StrayStart>(&b).map_err(|e| e.to_string()));
            match rec {
                Err(e) => s.blocked.push(format!("an unended-start record ({}) cannot be read ({e})", path.display())),
                Ok(r) => match stray_state(&r) {
                    StrayState::Gone => remove_record(&path, r.pid),
                    StrayState::Alive => s.blocked.push(format!("a service start (pid {}) could not be ended and may still take the service's lock", r.pid)),
                    StrayState::Unverifiable(why) => s.blocked.push(format!("a service start (pid {}) could not be ended, and {why}", r.pid)),
                },
            }
        } else if name.starts_with(RESERVE_PREFIX) {
            let rec = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<StartReservation>(&b).map_err(|e| e.to_string()));
            let r = match rec {
                Err(e) => {
                    s.blocked.push(format!("a start reservation ({}) cannot be read ({e})", path.display()));
                    continue;
                }
                Ok(r) => r,
            };
            // Published: daemon.json names this very start, pid AND creation
            // time, stamped by its publisher once it held the instance lock.
            // R14-E: nothing else settles it as published; a record that
            // cannot be read proves nothing (the process is judged below).
            let published = matches!(&record, RecordRead::Present(i) if i.is_of(r.pid, r.created));
            if published {
                remove_record(&path, r.pid);
                continue;
            }
            match stray_state(&StrayStart { pid: r.pid, created: r.created }) {
                StrayState::Gone => remove_record(&path, r.pid),
                StrayState::Alive => s.pending.push(StartUnderWay {
                    pid: r.pid,
                    created: r.created,
                    text: format!("a service start (pid {}) is under way: it has not published its record yet", r.pid),
                }),
                StrayState::Unverifiable(why) => s.blocked.push(format!("a service start (pid {}) is reserved, and {why}", r.pid)),
            }
        }
    }
    s
}

fn remove_record(path: &Path, pid: u32) {
    if let Err(e) = std::fs::remove_file(path) {
        log::warn!("the record of a settled start (pid {pid}) could not be removed: {e}");
    }
}

/// Under the gate: Ok once no start blocks and none is under way. A start
/// under way is waited for until `deadline` (THIS caller's bound; the start
/// itself is never ended for it), `on_blocked` told when the wait begins.
fn settle_starts(dir: &Path, deadline: Instant, on_blocked: &dyn Fn()) -> anyhow::Result<()> {
    loop {
        let s = live_starts(dir);
        if !s.blocked.is_empty() || s.pending.is_empty() {
            return s.refusal();
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return s.refusal();
        }
        on_blocked();
        // A poll of the start's record (the record is the signal).
        std::thread::sleep(GATE_POLL.min(left));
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
    let deadline = Instant::now() + gate_wait;
    let told = std::cell::Cell::new(false);
    let once = || {
        if !told.replace(true) {
            on_blocked();
        }
    };
    let held = acquire_with(dir, gate_wait, &once)?;
    quiesce_held(&held, deadline, &once)?;
    Ok(held)
}

/// R13-E: the quiesce itself, under a gate the caller already holds (a
/// deploy takes the gate, checks what it would deploy, and only then stops
/// the service). First every start under way is waited for, bounded by
/// `deadline`: an admitted start (its starter may have died) that has not
/// published yet would otherwise take the lock after the service was called
/// stopped. `on_blocked` is told when that wait begins.
pub(crate) fn quiesce_held(held: &GateHeld, deadline: Instant, on_blocked: &dyn Fn()) -> anyhow::Result<()> {
    let dir = held.dir();
    settle_starts(dir, deadline, on_blocked)?;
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
    // Under the same gate nothing new was admitted; this sees what the
    // first look could not have settled (nothing is waited for now).
    live_starts(dir).refusal()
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
    let deadline = Instant::now() + gate_wait;
    let gate = acquire_with(dir, gate_wait, &|| {})?;
    // R12-E: one handoff at a time. A second one would replace the first's
    // marker while the first's updater still swaps, and its abort would then
    // remove the only hold. R13-E: decided BEFORE the service is stopped.
    match gate.holding_update() {
        Holding::Nothing => {}
        Holding::Update(m) => return Err(UpdateHeld(format!("{} (handed off first; this update waits for it)", update_text(&m))).into()),
        Holding::Unverifiable(why) => return Err(UpdateHeld(unverifiable_text(dir, &why)).into()),
    }
    quiesce_held(&gate, deadline, &|| {})?;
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

    /// R16-E: paths whose identity `file_key` cannot read (a volume or a
    /// redirector without `FileIdInfo`), for the tests that need one.
    pub(crate) static NO_IDENTITY: parking_lot::Mutex<Vec<PathBuf>> = parking_lot::Mutex::new(Vec::new());

    type HeldHook = Box<dyn Fn() + Send>;
    /// R16-E: run by `same_bytes_held` while it holds both files open (keyed
    /// by the second file's path), once.
    pub(crate) static HELD_HOOKS: parking_lot::Mutex<Vec<(PathBuf, HeldHook)>> = parking_lot::Mutex::new(Vec::new());

    pub(crate) fn held_hook(p: &Path) {
        let hook = {
            let mut hooks = HELD_HOOKS.lock();
            let at = hooks.iter().position(|(q, _)| q == p);
            at.map(|k| hooks.remove(k).1)
        };
        if let Some(hook) = hook {
            hook();
        }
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
        if let Ok(ev) = std::env::var(GO_EVENT_ENV) {
            // R13-E: paused on a named event the TEST owns (it outlives the
            // starter, whose stdin pipe would close with it).
            use windows::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
            // SAFETY: plain open by name; the handle lives until exit.
            let h = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &windows::core::HSTRING::from(ev)) }.unwrap_or_else(|_| std::process::exit(5));
            // SAFETY: valid handle.
            if unsafe { WaitForSingleObject(h, 120_000) } != WAIT_OBJECT_0 {
                std::process::exit(4);
            }
        } else if std::env::var_os("PULSE_R10E_FAKE_NOPAUSE").is_none() {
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
            token: format!("fake-{}", uuid::Uuid::new_v4().simple()),
            pid: std::process::id(),
            proto: crate::protocol::PROTO,
        };
        publish_record(&dir.join("daemon.json"), &info).unwrap();
        for conn in l.incoming() {
            let Ok(mut s) = conn else { continue };
            let dir = dir.clone();
            std::thread::spawn(move || {
                while let Ok(msg) = crate::protocol::read_frame::<_, crate::protocol::C2D>(&mut s) {
                    // R16-E (update safety): every request this service is
                    // sent, by its variant, one per line.
                    let kind: String = format!("{msg:?}").chars().take_while(|c| c.is_alphanumeric()).collect();
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(RECEIVED_LOG)) {
                        let _ = writeln!(f, "{kind}");
                    }
                    if matches!(msg, crate::protocol::C2D::Shutdown) {
                        std::fs::write(dir.join("shutdown-received"), b"1").unwrap();
                        std::process::exit(0);
                    }
                }
            });
        }
    }

    /// R16-E: the fake service's log of the requests it was sent.
    pub(crate) const RECEIVED_LOG: &str = "fake-received.log";

    /// The fake service as a command (this test binary, that one test).
    pub(crate) fn fake_daemon(dir: &Path) -> Command {
        let mut c = crate::hidden_command(std::env::current_exe().unwrap());
        c.args(["gui::daemon_gate::tests::fake_daemon_child", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PULSE_R10E_FAKE_DAEMON", dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c
    }

    /// R13-E: the fake service waits on this named event (instead of its
    /// stdin) before it takes its lock.
    pub(crate) const GO_EVENT_ENV: &str = "PULSE_R13E_GO_EVENT";
    /// R13-E: a start admitted by its starter's nonce pauses on this named
    /// event between its first admission check and its reservation.
    pub(crate) const PAUSE_ADMIT_ENV: &str = "PULSE_R13E_PAUSE_ADMIT";

    /// (test processes only) If `env` names an event: say `said` on stdout,
    /// then wait for that event.
    pub(crate) fn pause_point(env: &str, said: &str) {
        let Ok(ev) = std::env::var(env) else {
            return;
        };
        use windows::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
        // SAFETY: plain open by name; the handle lives until exit.
        let h = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &windows::core::HSTRING::from(ev)) }.unwrap_or_else(|_| std::process::exit(5));
        println!("{said}");
        std::io::stdout().flush().unwrap();
        // SAFETY: valid handle.
        if unsafe { WaitForSingleObject(h, 120_000) } != WAIT_OBJECT_0 {
            std::process::exit(4);
        }
    }

    /// A named manual-reset event the test owns: a fake service started with
    /// `name` in `GO_EVENT_ENV` is paused before its lock until `go`.
    pub(crate) struct GoEvent {
        pub name: String,
        h: HANDLE,
    }
    impl GoEvent {
        pub(crate) fn new() -> GoEvent {
            use windows::Win32::System::Threading::CreateEventW;
            let name = format!("Local\\pulse-r13e-go-{}", uuid::Uuid::new_v4().simple());
            // SAFETY: plain creation; closed in Drop.
            let h = unsafe { CreateEventW(None, true, false, &windows::core::HSTRING::from(name.as_str())) }.expect("create the go event");
            GoEvent { name, h }
        }
        pub(crate) fn go(&self) {
            // SAFETY: valid event handle.
            unsafe { windows::Win32::System::Threading::SetEvent(self.h) }.expect("set the go event");
        }
    }
    impl Drop for GoEvent {
        fn drop(&mut self) {
            // SAFETY: owned handle, closed once.
            unsafe {
                let _ = CloseHandle(self.h);
            }
        }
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
        /// End the child by this handle (R15-E: a start that exits under
        /// a test's hook).
        pub(crate) fn kill(&self) {
            // SAFETY: valid handle with PROCESS_TERMINATE.
            unsafe {
                let _ = windows::Win32::System::Threading::TerminateProcess(self.0, 1);
            }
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
